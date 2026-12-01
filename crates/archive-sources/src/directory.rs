//! Bounded workspace directory acquisition through an injected HTTP transport.
//! This module never reads credentials, constructs a client or opens a network
//! connection. The application explicitly selects `directory_transport` for
//! the fixed official-HTTPS transport after database admission.

use std::{collections::BTreeSet, fmt, sync::Arc, time::Duration, time::SystemTime};

pub use archive_core::directory::{
    DirectoryError, DirectoryMember, DirectoryScope, DirectorySnapshot, DirectorySource,
    WorkspaceDirectoryScope,
};
use archive_core::{
    directory::{
        DirectoryAccountKind, MAX_DIRECTORY_MEMBERS, MAX_DIRECTORY_PAGES, sanitize_directory_name,
        validate_workspace_name,
    },
    membership::{MAX_MEMBERSHIP_VIEWERS, valid_slack_id},
};
use async_trait::async_trait;
use serde_json::Value;
use tokio::{sync::Mutex, time::Instant};

pub const DIRECTORY_PAGE_SIZE: usize = 200;
pub const DIRECTORY_MAX_RESPONSE_BYTES: usize = 1024 * 1024;
pub const DIRECTORY_MAX_INPUT_BYTES: usize = 32 * 1024 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_ACQUISITION_TIMEOUT: Duration = Duration::from_secs(300);

/// Closed endpoints only. The transport supplies a fixed limit of
/// DIRECTORY_PAGE_SIZE for UsersList, with no caller-selected URL or headers.
#[derive(Clone, Eq, PartialEq)]
pub enum DirectoryRequest {
    AuthTest,
    UsersList { cursor: Option<String> },
}

impl DirectoryRequest {
    pub fn endpoint(&self) -> &'static str {
        match self {
            Self::AuthTest => "auth.test",
            Self::UsersList { .. } => "users.list",
        }
    }

    pub fn http_method(&self) -> &'static str {
        match self {
            Self::AuthTest => "POST",
            Self::UsersList { .. } => "GET",
        }
    }

    fn pacing(&self) -> (usize, Duration) {
        match self {
            Self::AuthTest => (0, Duration::from_millis(250)),
            Self::UsersList { .. } => (1, Duration::from_millis(1500)),
        }
    }
}

impl fmt::Debug for DirectoryRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DirectoryRequest")
            .field("method", &self.endpoint())
            .finish_non_exhaustive()
    }
}

/// The transport must bound streamed body bytes BEFORE allocating this response,
/// reject duplicate/invalid Retry-After headers, and avoid retaining error bodies.
/// Source validation also enforces these body bounds for injected transports.
pub struct DirectoryHttpResponse {
    pub status: u16,
    pub retry_after_seconds: Option<u32>,
    pub body: Vec<u8>,
}

/// Implementations use only Slack's official HTTPS endpoints, no redirects or
/// implicit proxies, bounded headers/body and request timeout. Credentials,
/// cursors, raw responses and provider error strings must never be logged.
#[async_trait]
pub trait DirectoryHttpTransport: Send + Sync {
    async fn execute(
        &self,
        request: DirectoryRequest,
    ) -> Result<DirectoryHttpResponse, DirectoryError>;
}

#[derive(Clone, Debug)]
pub struct DirectoryFetchLimits {
    pub max_pages: u32,
    pub max_input_bytes: usize,
    pub max_members: usize,
    pub timeout: Duration,
}

impl Default for DirectoryFetchLimits {
    fn default() -> Self {
        Self {
            max_pages: MAX_DIRECTORY_PAGES,
            max_input_bytes: DIRECTORY_MAX_INPUT_BYTES,
            max_members: MAX_DIRECTORY_MEMBERS,
            timeout: Duration::from_secs(240),
        }
    }
}

impl DirectoryFetchLimits {
    fn validate(&self) -> Result<(), DirectoryError> {
        if !(1..=MAX_DIRECTORY_PAGES).contains(&self.max_pages)
            || !(1..=DIRECTORY_MAX_INPUT_BYTES).contains(&self.max_input_bytes)
            || !(1..=MAX_DIRECTORY_MEMBERS).contains(&self.max_members)
            || self.timeout.is_zero()
            || self.timeout > MAX_ACQUISITION_TIMEOUT
        {
            return Err(DirectoryError::Configuration);
        }
        Ok(())
    }
}

#[derive(Default)]
struct Schedule {
    next: [Option<Instant>; 2],
    paused_until: Option<Instant>,
}

/// One transport/token instance, shared by all acquisitions. Per-method pacing
/// and 429 pause survive cancellation within this instance. The application must
/// persist retry deadlines across process restarts and coordinate other workers.
pub struct SlackDirectorySource {
    transport: Arc<dyn DirectoryHttpTransport>,
    limits: DirectoryFetchLimits,
    schedule: Mutex<Schedule>,
}

impl SlackDirectorySource {
    pub fn new(
        transport: Arc<dyn DirectoryHttpTransport>,
        limits: DirectoryFetchLimits,
    ) -> Result<Self, DirectoryError> {
        limits.validate()?;
        Ok(Self {
            transport,
            limits,
            schedule: Mutex::new(Schedule::default()),
        })
    }

    async fn request(
        &self,
        request: DirectoryRequest,
        input_bytes: &mut usize,
    ) -> Result<Value, DirectoryError> {
        let (index, spacing) = request.pacing();
        let mut schedule = self.schedule.lock().await;
        if let Some(remaining) = schedule
            .paused_until
            .and_then(|until| until.checked_duration_since(Instant::now()))
            .filter(|remaining| !remaining.is_zero())
        {
            let seconds = remaining.as_secs() + u64::from(remaining.subsec_nanos() != 0);
            return Err(DirectoryError::RateLimited {
                retry_after_seconds: u32::try_from(seconds)
                    .map_err(|_| DirectoryError::Unavailable)?,
            });
        }
        if let Some(next) = schedule.next[index] {
            tokio::time::sleep_until(next).await;
        }
        schedule.next[index] = Some(Instant::now() + spacing);
        let response = tokio::time::timeout(REQUEST_TIMEOUT, self.transport.execute(request))
            .await
            .map_err(|_| DirectoryError::Unavailable)?;
        let result = response.and_then(|response| self.parse_response(response, input_bytes));
        if let Err(DirectoryError::RateLimited {
            retry_after_seconds,
        }) = &result
        {
            schedule.paused_until = Some(
                Instant::now()
                    .checked_add(Duration::from_secs(u64::from(*retry_after_seconds)))
                    .ok_or(DirectoryError::Unavailable)?,
            );
        }
        result
    }

    fn parse_response(
        &self,
        response: DirectoryHttpResponse,
        input_bytes: &mut usize,
    ) -> Result<Value, DirectoryError> {
        if !(100..=599).contains(&response.status) {
            return Err(DirectoryError::Incomplete);
        }
        match response.status {
            429 => return Err(rate_limited(response.retry_after_seconds)),
            401 | 403 => return Err(DirectoryError::Rejected),
            200..=299 => {}
            _ => return Err(DirectoryError::Unavailable),
        }
        if response.body.len() > DIRECTORY_MAX_RESPONSE_BYTES {
            return Err(DirectoryError::Capacity);
        }
        *input_bytes = input_bytes
            .checked_add(response.body.len())
            .filter(|bytes| *bytes <= self.limits.max_input_bytes)
            .ok_or(DirectoryError::Capacity)?;
        let value: Value =
            serde_json::from_slice(&response.body).map_err(|_| DirectoryError::Incomplete)?;
        match value.get("ok").and_then(Value::as_bool) {
            Some(true) => Ok(value),
            Some(false) => Err(match value.get("error").and_then(Value::as_str) {
                Some("ratelimited") => rate_limited(response.retry_after_seconds),
                Some(
                    "invalid_auth"
                    | "not_authed"
                    | "token_expired"
                    | "token_revoked"
                    | "account_inactive"
                    | "missing_scope"
                    | "not_allowed_token_type"
                    | "no_permission"
                    | "access_denied"
                    | "team_access_not_granted"
                    | "org_login_required"
                    | "restricted_action"
                    | "ekm_access_denied",
                ) => DirectoryError::Rejected,
                Some("invalid_cursor") | None => DirectoryError::Incomplete,
                Some(_) => DirectoryError::Unavailable,
            }),
            None => Err(DirectoryError::Incomplete),
        }
    }

    async fn acquire_complete(
        &self,
        scope: &WorkspaceDirectoryScope,
        legacy_target: Option<&DirectoryScope>,
        observed_at: SystemTime,
    ) -> Result<DirectorySnapshot, DirectoryError> {
        let mut input_bytes = 0;
        let auth = self
            .request(DirectoryRequest::AuthTest, &mut input_bytes)
            .await?;
        // A user token or org-wide identity must not provision a workspace.
        if auth.get("team_id").and_then(Value::as_str) != Some(scope.team_id.as_str())
            || !auth
                .get("bot_id")
                .and_then(Value::as_str)
                .is_some_and(|id| valid_slack_id(id, b"B"))
            || !auth
                .get("user_id")
                .and_then(Value::as_str)
                .is_some_and(|id| valid_slack_id(id, b"UW"))
            || auth
                .get("is_enterprise_install")
                .is_some_and(|value| value.as_bool() != Some(false))
        {
            return Err(DirectoryError::Rejected);
        }
        let workspace_name = auth
            .get("team")
            .and_then(Value::as_str)
            .ok_or(DirectoryError::Incomplete)?;
        validate_workspace_name(workspace_name)?;
        let workspace_name = workspace_name.to_owned();
        let mut pages = 0;
        let mut cursor = None;
        let mut cursors = BTreeSet::new();
        let mut users = BTreeSet::new();
        let mut members = Vec::new();
        let mut account_kinds = Vec::new();
        let mut eligible = 0;
        loop {
            if pages >= self.limits.max_pages {
                return Err(DirectoryError::Capacity);
            }
            let page = self
                .request(DirectoryRequest::UsersList { cursor }, &mut input_bytes)
                .await?;
            pages += 1;
            let entries = page
                .get("members")
                .and_then(Value::as_array)
                .ok_or(DirectoryError::Incomplete)?;
            if entries.len() > DIRECTORY_PAGE_SIZE {
                return Err(DirectoryError::Capacity);
            }
            for entry in entries {
                let (member, kind) = parse_member(entry, &scope.team_id)?;
                if !users.insert(member.user_id.clone()) {
                    return Err(DirectoryError::Incomplete);
                }
                eligible += usize::from(member.eligible);
                if members.len() >= self.limits.max_members || eligible > MAX_MEMBERSHIP_VIEWERS {
                    return Err(DirectoryError::Capacity);
                }
                account_kinds.push((member.user_id.clone(), kind));
                members.push(member);
            }
            let next = page
                .get("response_metadata")
                .and_then(|metadata| metadata.get("next_cursor"))
                .and_then(Value::as_str)
                .ok_or(DirectoryError::Incomplete)?;
            if page
                .get("is_limited")
                .is_some_and(|value| value.as_bool() != Some(false))
                || page
                    .get("has_more")
                    .is_some_and(|value| value.as_bool() != Some(!next.is_empty()))
                || page
                    .get("warning")
                    .is_some_and(|value| value.as_str() != Some(""))
                || page
                    .get("response_metadata")
                    .and_then(|m| m.get("warnings"))
                    .is_some_and(|value| {
                        value.as_array().is_none_or(|warnings| !warnings.is_empty())
                    })
            {
                return Err(DirectoryError::Incomplete);
            }
            if next.is_empty() {
                break;
            }
            if !valid_cursor(next) || !cursors.insert(next.to_owned()) {
                return Err(DirectoryError::Incomplete);
            }
            cursor = Some(next.to_owned());
        }
        DirectorySnapshot::for_verified_accounts(
            scope.clone(),
            legacy_target.cloned(),
            workspace_name,
            members,
            account_kinds,
            observed_at.into(),
            pages,
        )
    }

    async fn acquire_bounded(
        &self,
        scope: &WorkspaceDirectoryScope,
        legacy_target: Option<&DirectoryScope>,
    ) -> Result<DirectorySnapshot, DirectoryError> {
        scope.validate()?;
        let observed_at = SystemTime::now();
        let deadline = Instant::now() + self.limits.timeout;
        let result = tokio::time::timeout_at(
            deadline,
            self.acquire_complete(scope, legacy_target, observed_at),
        )
        .await
        .map_err(|_| DirectoryError::Unavailable)?;
        // Also bound an immediately-ready transport or CPU-only parse. Preserve
        // an observed Retry-After even if error parsing reached the deadline.
        if Instant::now() >= deadline && result.is_ok() {
            return Err(DirectoryError::Unavailable);
        }
        result
    }
}

#[async_trait]
impl DirectorySource for SlackDirectorySource {
    async fn acquire(&self, scope: &DirectoryScope) -> Result<DirectorySnapshot, DirectoryError> {
        scope.validate()?;
        self.acquire_bounded(&scope.workspace_scope(), Some(scope))
            .await
    }

    async fn acquire_workspace(
        &self,
        scope: &WorkspaceDirectoryScope,
    ) -> Result<DirectorySnapshot, DirectoryError> {
        self.acquire_bounded(scope, None).await
    }
}

fn rate_limited(seconds: Option<u32>) -> DirectoryError {
    seconds
        .map(|retry_after_seconds| DirectoryError::RateLimited {
            retry_after_seconds,
        })
        .unwrap_or(DirectoryError::Incomplete)
}

fn valid_cursor(cursor: &str) -> bool {
    !cursor.is_empty() && cursor.len() <= 1024 && cursor.bytes().all(|byte| byte.is_ascii_graphic())
}

fn parse_member(
    value: &Value,
    team_id: &str,
) -> Result<(DirectoryMember, DirectoryAccountKind), DirectoryError> {
    let user_id = value
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| valid_slack_id(id, b"UW"))
        .ok_or(DirectoryError::Incomplete)?;
    let deleted = value.get("deleted").and_then(Value::as_bool);
    let bot = value.get("is_bot").and_then(Value::as_bool);
    let app = value.get("is_app_user").and_then(Value::as_bool);
    let restricted = value.get("is_restricted").and_then(Value::as_bool);
    let ultra_restricted = value.get("is_ultra_restricted").and_then(Value::as_bool);
    let bot_id = match value.get("bot_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(id)) if valid_slack_id(id, b"B") => Some(id.clone()),
        Some(_) => return Err(DirectoryError::Incomplete),
    };
    // Missing/wrongly typed flags make only this entry ineligible, including
    // is_app_user omissions. They must never default to a personal account.
    let kind = match value.get("team_id").and_then(Value::as_str) {
        None => DirectoryAccountKind::Unknown,
        Some(source_team) if source_team != team_id => DirectoryAccountKind::Foreign,
        _ if deleted == Some(true) => DirectoryAccountKind::Deleted,
        _ if bot == Some(true)
            || app == Some(true)
            || bot_id.is_some()
            || user_id == "USLACKBOT" =>
        {
            DirectoryAccountKind::Bot
        }
        _ if restricted == Some(true) || ultra_restricted == Some(true) => {
            DirectoryAccountKind::Guest
        }
        _ if deleted == Some(false)
            && bot == Some(false)
            && app == Some(false)
            && restricted == Some(false)
            && ultra_restricted == Some(false) =>
        {
            DirectoryAccountKind::Personal
        }
        _ => DirectoryAccountKind::Unknown,
    };
    let eligible = kind == DirectoryAccountKind::Personal;
    let profile = value.get("profile");
    let display_name = [
        profile.and_then(|profile| profile.get("display_name")),
        profile.and_then(|profile| profile.get("real_name")),
        value.get("real_name"),
        value.get("name"),
    ]
    .into_iter()
    .flatten()
    .filter_map(Value::as_str)
    .map(sanitize_directory_name)
    .find(|name| !name.is_empty())
    .unwrap_or_default();
    Ok((
        DirectoryMember {
            user_id: user_id.to_owned(),
            display_name,
            eligible,
            deleted: deleted.unwrap_or(true),
            bot_id,
        },
        kind,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::VecDeque, sync::Mutex as StdMutex};

    use serde_json::json;
    use uuid::Uuid;

    type Reply = Result<DirectoryHttpResponse, DirectoryError>;

    struct FakeTransport {
        replies: StdMutex<VecDeque<Reply>>,
        requests: StdMutex<Vec<DirectoryRequest>>,
    }

    impl FakeTransport {
        fn new(replies: impl IntoIterator<Item = Reply>) -> Arc<Self> {
            Arc::new(Self {
                replies: StdMutex::new(replies.into_iter().collect()),
                requests: StdMutex::new(Vec::new()),
            })
        }
    }

    #[async_trait]
    impl DirectoryHttpTransport for FakeTransport {
        async fn execute(&self, request: DirectoryRequest) -> Reply {
            self.requests.lock().unwrap().push(request);
            self.replies
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Err(DirectoryError::Unavailable))
        }
    }

    fn scope() -> DirectoryScope {
        DirectoryScope {
            workspace_id: Uuid::from_u128(1),
            team_id: "TSYNTHETIC".into(),
            channel_id: Uuid::from_u128(2),
            channel_slack_id: "CSYNTHETIC".into(),
        }
    }

    fn response(value: Value) -> Reply {
        Ok(DirectoryHttpResponse {
            status: 200,
            retry_after_seconds: None,
            body: serde_json::to_vec(&value).unwrap(),
        })
    }

    fn auth() -> Reply {
        response(
            json!({"ok": true, "team_id": "TSYNTHETIC", "bot_id": "BSYNTHETIC",
            "user_id": "USYNBOT", "team": "合成workspace", "is_enterprise_install": false}),
        )
    }

    fn user(id: &str) -> Value {
        json!({"id": id, "team_id": "TSYNTHETIC", "deleted": false,
            "is_bot": false, "is_app_user": false, "is_restricted": false, "is_ultra_restricted": false,
            "profile": {"display_name": "  合成\u{0000}名前  ",
                "email": "never-retained@example.invalid"}})
    }

    fn page(users: Vec<Value>, next: &str) -> Reply {
        response(json!({"ok": true, "members": users,
            "response_metadata": {"next_cursor": next}}))
    }

    fn source(transport: Arc<FakeTransport>) -> SlackDirectorySource {
        SlackDirectorySource::new(transport, DirectoryFetchLimits::default()).unwrap()
    }

    fn error(result: Result<DirectorySnapshot, DirectoryError>) -> DirectoryError {
        match result {
            Ok(_) => panic!("unexpected complete directory"),
            Err(error) => error,
        }
    }

    #[tokio::test]
    async fn complete_two_pages_retains_only_account_metadata_and_start_time() {
        let transport = FakeTransport::new([
            auth(),
            page(
                (0..DIRECTORY_PAGE_SIZE)
                    .map(|index| user(&format!("USYN{index}")))
                    .collect(),
                "opaque-next",
            ),
            page(vec![user("WBETA")], ""),
        ]);
        let before = SystemTime::now();
        let result = source(transport.clone()).acquire(&scope()).await.unwrap();
        assert!(result.scope() == &scope().workspace_scope());
        assert_eq!(result.workspace_name(), Some("合成workspace"));
        assert_eq!(result.pages(), 2);
        assert_eq!(result.members().len(), 201);
        assert!(result.members().iter().all(|member| member.eligible));
        assert_eq!(result.members()[0].display_name, "合成名前");
        let observed_at: SystemTime = result.observed_at().into();
        assert!(observed_at >= before);
        assert!(observed_at < SystemTime::now());
        assert_eq!(
            *transport.requests.lock().unwrap(),
            vec![
                DirectoryRequest::AuthTest,
                DirectoryRequest::UsersList { cursor: None },
                DirectoryRequest::UsersList {
                    cursor: Some("opaque-next".into())
                }
            ]
        );
    }

    #[tokio::test]
    async fn team_mismatch_and_non_bot_auth_are_rejected_before_listing() {
        for value in [
            json!({"ok": true, "team_id": "TOTHER", "bot_id": "BBOT", "user_id": "UBOT"}),
            json!({"ok": true, "team_id": "TSYNTHETIC", "user_id": "UPERSON"}),
            json!({"ok": true, "team_id": "TSYNTHETIC", "bot_id": "BBOT",
                "user_id": "UBOT", "is_enterprise_install": true}),
        ] {
            let transport = FakeTransport::new([response(value)]);
            assert_eq!(
                error(source(transport.clone()).acquire(&scope()).await),
                DirectoryError::Rejected
            );
            assert_eq!(transport.requests.lock().unwrap().len(), 1);
        }
    }

    #[tokio::test]
    async fn workspace_names_require_verified_auth_metadata_and_complete_pagination() {
        for name in [
            Value::Null,
            json!(""),
            json!(" bad"),
            json!("bad\nname"),
            json!("bad\u{202e}name"),
            json!("名".repeat(257)),
        ] {
            let transport = FakeTransport::new([response(
                json!({"ok":true,"team_id":"TSYNTHETIC","bot_id":"BBOT","user_id":"UBOT","team":name}),
            )]);
            assert_eq!(
                error(
                    source(transport.clone())
                        .acquire_workspace(&scope().workspace_scope())
                        .await
                ),
                DirectoryError::Incomplete
            );
            assert_eq!(transport.requests.lock().unwrap().len(), 1);
        }
        let result = source(FakeTransport::new([
            auth(),
            page(vec![user("UPERSON")], ""),
        ]))
        .acquire_workspace(&scope().workspace_scope())
        .await
        .unwrap();
        assert!(result.legacy_target().is_none());
        assert_eq!(result.workspace_name(), Some("合成workspace"));
    }

    #[tokio::test]
    async fn complete_account_classification_never_promotes_guests_or_unknown_flags() {
        let mut guest = user("UGUEST");
        guest["is_restricted"] = true.into();
        let mut ultra = user("UULTRA");
        ultra["is_ultra_restricted"] = true.into();
        let mut unknown = user("UUNKNOWN");
        unknown.as_object_mut().unwrap().remove("is_restricted");
        let mut wrong_type = user("UWRONG");
        wrong_type["is_ultra_restricted"] = "false".into();
        let snapshot = source(FakeTransport::new([
            auth(),
            page(vec![guest, ultra, unknown, wrong_type, user("UPERSON")], ""),
        ]))
        .acquire_workspace(&scope().workspace_scope())
        .await
        .unwrap();
        assert_eq!(snapshot.members().iter().filter(|m| m.eligible).count(), 1);
        let kinds: std::collections::BTreeMap<_, _> =
            snapshot.account_kinds().unwrap().iter().cloned().collect();
        assert_eq!(kinds["UGUEST"], DirectoryAccountKind::Guest);
        assert_eq!(kinds["UULTRA"], DirectoryAccountKind::Guest);
        assert_eq!(kinds["UUNKNOWN"], DirectoryAccountKind::Unknown);
        assert_eq!(kinds["UWRONG"], DirectoryAccountKind::Unknown);
        assert_eq!(kinds["UPERSON"], DirectoryAccountKind::Personal);
        let limited = FakeTransport::new([
            auth(),
            response(json!({"ok":true,"members":[],"warning":"synthetic-partial",
            "response_metadata":{"next_cursor":""}})),
        ]);
        assert_eq!(
            error(
                source(limited)
                    .acquire_workspace(&scope().workspace_scope())
                    .await
            ),
            DirectoryError::Incomplete
        );
    }

    #[tokio::test]
    async fn partial_429_returns_wait_and_preserves_instance_pause() {
        let transport = FakeTransport::new([
            auth(),
            page(vec![user("UALPHA")], "next"),
            Ok(DirectoryHttpResponse {
                status: 429,
                retry_after_seconds: Some(3600),
                body: b"secret-provider-body".to_vec(),
            }),
        ]);
        let source = source(transport.clone());
        assert_eq!(
            error(source.acquire(&scope()).await),
            DirectoryError::RateLimited {
                retry_after_seconds: 3600
            }
        );
        assert!(matches!(
            error(source.acquire(&scope()).await),
            DirectoryError::RateLimited { .. }
        ));
        assert_eq!(transport.requests.lock().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn duplicate_users_and_missing_or_cycling_cursor_never_publish() {
        let cases = [
            vec![auth(), page(vec![user("UALPHA"), user("UALPHA")], "")],
            vec![auth(), response(json!({"ok": true, "members": []}))],
            vec![auth(), page(vec![], "next"), page(vec![], "next")],
            vec![
                auth(),
                page(vec![user("UALPHA")], "next"),
                page(vec![user("UALPHA")], ""),
            ],
            vec![auth(), page(vec![], "invalid cursor")],
            vec![
                auth(),
                response(json!({"ok": true, "members": [], "has_more": true,
                    "response_metadata": {"next_cursor": ""}})),
            ],
        ];
        for replies in cases {
            assert_eq!(
                error(source(FakeTransport::new(replies)).acquire(&scope()).await),
                DirectoryError::Incomplete
            );
        }
    }

    #[tokio::test]
    async fn bot_app_foreign_deleted_slackbot_and_unknown_flags_are_ineligible() {
        let mut bot = user("UBOT");
        bot["is_bot"] = true.into();
        bot["bot_id"] = "BBOT".into();
        let mut app = user("UAPP");
        app["is_app_user"] = true.into();
        let mut foreign = user("UFOREIGN");
        foreign["team_id"] = "TOTHER".into();
        let mut deleted = user("UDELETED");
        deleted["deleted"] = true.into();
        let mut unknown = user("UUNKNOWN");
        unknown.as_object_mut().unwrap().remove("is_app_user");
        let mut wrong_type = user("UWRONG");
        wrong_type["is_bot"] = "false".into();
        let result = source(FakeTransport::new([
            auth(),
            page(
                vec![
                    bot,
                    app,
                    foreign,
                    deleted,
                    unknown,
                    wrong_type,
                    user("USLACKBOT"),
                    user("UPERSON"),
                ],
                "",
            ),
        ]))
        .acquire(&scope())
        .await
        .unwrap();
        assert_eq!(
            result
                .members()
                .iter()
                .filter(|member| member.eligible)
                .count(),
            1
        );
        assert_eq!(result.members().last().unwrap().user_id, "UPERSON");
    }

    #[tokio::test]
    async fn limits_and_partial_provider_failure_return_no_snapshot() {
        let transport = FakeTransport::new([
            auth(),
            page(vec![user("UALPHA")], "next"),
            Err(DirectoryError::Unavailable),
        ]);
        assert_eq!(
            error(source(transport).acquire(&scope()).await),
            DirectoryError::Unavailable
        );
        let limits = DirectoryFetchLimits {
            max_members: 1,
            ..DirectoryFetchLimits::default()
        };
        let source = SlackDirectorySource::new(
            FakeTransport::new([auth(), page(vec![user("UALPHA"), user("UBETA")], "")]),
            limits,
        )
        .unwrap();
        assert_eq!(
            error(source.acquire(&scope()).await),
            DirectoryError::Capacity
        );
        let source = SlackDirectorySource::new(
            FakeTransport::new([auth(), page(vec![], "next")]),
            DirectoryFetchLimits {
                max_pages: 1,
                ..DirectoryFetchLimits::default()
            },
        )
        .unwrap();
        assert_eq!(
            error(source.acquire(&scope()).await),
            DirectoryError::Capacity
        );
    }

    #[tokio::test]
    async fn timeout_and_oversized_responses_fail_closed() {
        struct Pending;
        #[async_trait]
        impl DirectoryHttpTransport for Pending {
            async fn execute(&self, _: DirectoryRequest) -> Reply {
                std::future::pending().await
            }
        }
        let source = SlackDirectorySource::new(
            Arc::new(Pending),
            DirectoryFetchLimits {
                timeout: Duration::from_millis(5),
                ..DirectoryFetchLimits::default()
            },
        )
        .unwrap();
        assert_eq!(
            error(source.acquire(&scope()).await),
            DirectoryError::Unavailable
        );
        let oversized = FakeTransport::new([Ok(DirectoryHttpResponse {
            status: 200,
            retry_after_seconds: None,
            body: vec![b' '; DIRECTORY_MAX_RESPONSE_BYTES + 1],
        })]);
        let bounded =
            SlackDirectorySource::new(oversized, DirectoryFetchLimits::default()).unwrap();
        assert_eq!(
            error(bounded.acquire(&scope()).await),
            DirectoryError::Capacity
        );
    }

    #[tokio::test]
    async fn errors_and_debug_never_include_provider_data_or_cursors() {
        let transport = FakeTransport::new([response(json!({
            "ok": false, "error": "secret-provider-body@example.invalid"
        }))]);
        let result = error(source(transport).acquire(&scope()).await);
        assert_eq!(result.to_string(), "directory_unavailable");
        assert_eq!(format!("{result:?}"), "Unavailable");
        let request = DirectoryRequest::UsersList {
            cursor: Some("secret-cursor".into()),
        };
        assert!(!format!("{request:?}").contains("secret-cursor"));
        assert_eq!(rate_limited(None), DirectoryError::Incomplete);
    }
}
