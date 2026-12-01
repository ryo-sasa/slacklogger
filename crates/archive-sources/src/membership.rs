//! Bounded, explicit-scope membership evidence acquisition.
//!
//! A completed traversal is not an atomic Slack point-in-time snapshot. The
//! caller owns attempt fencing, freshness (anchored to acquisition start), and
//! durable Retry-After scheduling. Nothing is published on a partial failure.
//! This source neither provisions identities nor collects profile metadata.

use std::{collections::BTreeSet, fmt, sync::Arc, time::Duration};

use crate::slack_api::{BudgetBinding, BudgetGateError, duration_seconds_ceil};
use archive_core::membership::{
    CompleteMembershipSnapshot, MembershipAttempt, MembershipScope, MembershipSource,
    MembershipSyncError, VerifiedWorkspaceDirectoryEvidence, valid_slack_id,
};
use archive_core::slack_budget::{
    SlackBudgetScope, SlackMethod, SlackMethodPolicy, SlackRequestBudget,
};
use async_trait::async_trait;
use reqwest::{Client, Method, redirect::Policy};
use serde_json::Value;
use tokio::{sync::Mutex, time::Instant};

pub const MEMBERSHIP_PAGE_SIZE: usize = 200;
pub const MEMBERSHIP_MAX_RESPONSE_BYTES: usize = 1024 * 1024;
pub const MEMBERSHIP_MAX_INPUT_BYTES: usize = 8 * 1024 * 1024;
const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_CURSOR_BYTES: usize = 4096;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_ACQUISITION_TIMEOUT: Duration = Duration::from_secs(300);
const API_BASE: &str = "https://slack.com/api/";

/// Independent opaque API credential. There is deliberately no raw accessor,
/// environment/file loader, serialization, or token-kind/scope inference.
pub struct MembershipToken(String);

impl MembershipToken {
    pub fn from_secret(value: impl Into<String>) -> Result<Self, MembershipSyncError> {
        let value = value.into();
        if value.is_empty()
            || value.len() > 4096
            || !value.bytes().all(|byte| byte.is_ascii_graphic())
        {
            return Err(MembershipSyncError::Configuration);
        }
        Ok(Self(value))
    }
}

impl fmt::Debug for MembershipToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("MembershipToken(REDACTED)")
    }
}

/// Closed methods and parameters: callers cannot supply URLs, headers, or a
/// larger page size. Debug omits identifiers and cursors.
#[derive(Clone, Eq, PartialEq)]
pub enum MembershipRequest {
    AuthTest,
    ConversationInfo {
        channel_id: String,
    },
    ConversationMembers {
        channel_id: String,
        cursor: Option<String>,
    },
    UserInfo {
        user_id: String,
    },
}

impl MembershipRequest {
    fn endpoint(&self) -> &'static str {
        match self {
            Self::AuthTest => "auth.test",
            Self::ConversationInfo { .. } => "conversations.info",
            Self::ConversationMembers { .. } => "conversations.members",
            Self::UserInfo { .. } => "users.info",
        }
    }

    fn validate(&self) -> Result<(), MembershipSyncError> {
        let valid = match self {
            Self::AuthTest => true,
            Self::ConversationInfo { channel_id } => valid_slack_id(channel_id, b"C"),
            Self::ConversationMembers { channel_id, cursor } => {
                valid_slack_id(channel_id, b"C") && cursor.as_deref().is_none_or(valid_cursor)
            }
            Self::UserInfo { user_id } => valid_slack_id(user_id, b"UW"),
        };
        if valid {
            Ok(())
        } else {
            Err(MembershipSyncError::Configuration)
        }
    }

    fn pacing(&self) -> (usize, Duration) {
        match self {
            Self::AuthTest => (0, Duration::from_millis(250)),
            Self::ConversationInfo { .. } => (1, Duration::from_millis(1500)),
            Self::ConversationMembers { .. } => (2, Duration::from_millis(750)),
            Self::UserInfo { .. } => (3, Duration::from_millis(750)),
        }
    }
}

impl fmt::Debug for MembershipRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MembershipRequest")
            .field("method", &self.endpoint())
            .finish_non_exhaustive()
    }
}

/// Only bounded status, parsed Retry-After, and bounded body cross the HTTP
/// boundary. Raw headers and provider error text are never retained in errors.
pub struct MembershipHttpResponse {
    status: u16,
    retry_after_seconds: Option<u32>,
    body: Vec<u8>,
}

impl MembershipHttpResponse {
    pub fn new(
        status: u16,
        retry_after: Option<&str>,
        body: Vec<u8>,
    ) -> Result<Self, MembershipSyncError> {
        if !(100..=599).contains(&status) || body.len() > MEMBERSHIP_MAX_RESPONSE_BYTES {
            return Err(MembershipSyncError::Incomplete);
        }
        let retry_after_seconds = retry_after.map(parse_retry_after).transpose()?;
        Ok(Self {
            status,
            retry_after_seconds,
            body,
        })
    }
}

impl fmt::Debug for MembershipHttpResponse {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MembershipHttpResponse")
            .field("status", &self.status)
            .field("body_bytes", &self.body.len())
            .finish_non_exhaustive()
    }
}

fn parse_retry_after(value: &str) -> Result<u32, MembershipSyncError> {
    if value.is_empty() || value.len() > 20 || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(MembershipSyncError::Incomplete);
    }
    // The core scheduling contract uses u32. An unrepresentable duration must
    // block rather than truncate, wrap, or schedule an earlier retry.
    value.parse().map_err(|_| MembershipSyncError::Blocked)
}

/// Implementations must not log request parameters, bodies, credentials, or
/// underlying HTTP errors. Fake implementations need no network or token.
#[async_trait]
pub trait MembershipHttpTransport: Send + Sync {
    fn budget_scope(&self) -> Option<&SlackBudgetScope> {
        None
    }

    async fn execute(
        &self,
        request: MembershipRequest,
    ) -> Result<MembershipHttpResponse, MembershipSyncError>;
}

/// Fixed official HTTPS transport. One mutex serializes all requests and keeps
/// per-method start deadlines even if a request is cancelled. Pacing is local
/// to this instance, not a cross-instance/process/workspace rate limiter.
pub struct ReqwestMembershipTransport {
    client: Client,
    token: MembershipToken,
    next_request: Mutex<[Option<Instant>; 4]>,
    budget: Option<BudgetBinding>,
}

impl fmt::Debug for ReqwestMembershipTransport {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ReqwestMembershipTransport(REDACTED)")
    }
}

impl ReqwestMembershipTransport {
    pub fn new(token: MembershipToken) -> Result<Self, MembershipSyncError> {
        let client = Client::builder()
            .no_proxy()
            .redirect(Policy::none())
            .timeout(REQUEST_TIMEOUT)
            .connect_timeout(Duration::from_secs(5))
            .build()
            .map_err(|_| MembershipSyncError::Configuration)?;
        Ok(Self {
            client,
            token,
            next_request: Mutex::new([None; 4]),
            budget: None,
        })
    }

    pub fn with_budget(
        mut self,
        budget: Arc<dyn SlackRequestBudget>,
        policy: SlackMethodPolicy,
    ) -> Result<Self, MembershipSyncError> {
        self.budget = Some(BudgetBinding::new(budget, policy));
        Ok(self)
    }

    async fn send(
        &self,
        request: &MembershipRequest,
    ) -> Result<MembershipHttpResponse, MembershipSyncError> {
        let mut query = Vec::new();
        match request {
            MembershipRequest::AuthTest => {}
            MembershipRequest::ConversationInfo { channel_id } => {
                query.push(("channel", channel_id.clone()));
            }
            MembershipRequest::ConversationMembers { channel_id, cursor } => {
                query.push(("channel", channel_id.clone()));
                query.push(("limit", MEMBERSHIP_PAGE_SIZE.to_string()));
                if let Some(cursor) = cursor {
                    query.push(("cursor", cursor.clone()));
                }
            }
            MembershipRequest::UserInfo { user_id } => {
                query.push(("user", user_id.clone()));
            }
        }
        let method = if matches!(request, MembershipRequest::AuthTest) {
            Method::POST
        } else {
            Method::GET
        };
        let mut response = self
            .client
            .request(method, format!("{API_BASE}{}", request.endpoint()))
            .bearer_auth(&self.token.0)
            .query(&query)
            .send()
            .await
            .map_err(|_| MembershipSyncError::Unavailable)?;
        let status = response.status().as_u16();
        let slack_method = SlackMethod::from_endpoint(request.endpoint())
            .ok_or(MembershipSyncError::Configuration)?;
        if status == 429
            && let Some(budget) = &self.budget
        {
            let wait = budget
                .record_rate_limit(slack_method, response.headers())
                .await
                .map_err(budget_membership_error)?;
            return Ok(MembershipHttpResponse {
                status,
                retry_after_seconds: Some(
                    u32::try_from(duration_seconds_ceil(wait))
                        .map_err(|_| MembershipSyncError::Blocked)?,
                ),
                body: Vec::new(),
            });
        }
        response
            .headers()
            .iter()
            .try_fold(0_usize, |size, (key, value)| {
                size.checked_add(key.as_str().len())
                    .and_then(|size| size.checked_add(value.as_bytes().len()))
                    .filter(|size| *size <= MAX_HEADER_BYTES)
                    .ok_or(MembershipSyncError::Incomplete)
            })?;
        let retry_after_seconds = if self.budget.is_some() {
            // The shared gate handles HTTP429 and JSON ratelimited atomically.
            // Do not reject malformed headers here before inspecting HTTP200:
            // doing so could lose its JSON rate-limit block.
            None
        } else {
            let retry_values = response.headers().get_all(reqwest::header::RETRY_AFTER);
            let mut retry_headers = retry_values.iter();
            let retry_after = retry_headers
                .next()
                .map(|value| value.to_str().map_err(|_| MembershipSyncError::Incomplete))
                .transpose()?;
            if retry_headers.next().is_some() {
                return Err(MembershipSyncError::Incomplete);
            }
            retry_after.map(parse_retry_after).transpose()?
        };
        // Status and Retry-After suffice on errors; do not consume or retain
        // upstream error bodies (in particular, never lose a valid 429 wait).
        if !(200..=299).contains(&status) {
            return Ok(MembershipHttpResponse {
                status,
                retry_after_seconds,
                body: Vec::new(),
            });
        }
        if response
            .content_length()
            .is_some_and(|size| size > MEMBERSHIP_MAX_RESPONSE_BYTES as u64)
        {
            return Err(MembershipSyncError::Incomplete);
        }
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| MembershipSyncError::Unavailable)?
        {
            let size = body
                .len()
                .checked_add(chunk.len())
                .ok_or(MembershipSyncError::Incomplete)?;
            if size > MEMBERSHIP_MAX_RESPONSE_BYTES {
                return Err(MembershipSyncError::Incomplete);
            }
            body.extend_from_slice(&chunk);
        }
        if let Some(budget) = &self.budget
            && let Some(wait) = budget
                .observe_json_rate_limit(slack_method, &body, response.headers())
                .await
                .map_err(budget_membership_error)?
        {
            return Err(budget_membership_error(BudgetGateError::Deferred(wait)));
        }
        Ok(MembershipHttpResponse {
            status,
            retry_after_seconds,
            body,
        })
    }
}

#[async_trait]
impl MembershipHttpTransport for ReqwestMembershipTransport {
    fn budget_scope(&self) -> Option<&SlackBudgetScope> {
        self.budget.as_ref().map(BudgetBinding::scope)
    }

    async fn execute(
        &self,
        request: MembershipRequest,
    ) -> Result<MembershipHttpResponse, MembershipSyncError> {
        request.validate()?;
        if let Some(budget) = &self.budget {
            let method = SlackMethod::from_endpoint(request.endpoint())
                .ok_or(MembershipSyncError::Configuration)?;
            budget
                .reserve(method)
                .await
                .map_err(budget_membership_error)?;
            return self.send(&request).await;
        }
        let (index, spacing) = request.pacing();
        let mut schedule = self.next_request.lock().await;
        if let Some(next) = schedule[index] {
            tokio::time::sleep_until(next).await;
        }
        schedule[index] = Some(Instant::now() + spacing);
        let result = tokio::time::timeout(REQUEST_TIMEOUT, self.send(&request))
            .await
            .map_err(|_| MembershipSyncError::Unavailable)?;
        drop(schedule);
        result
    }
}

#[derive(Clone, Debug)]
pub struct MembershipFetchLimits {
    pub max_pages: u32,
    pub max_input_bytes: usize,
    pub max_member_entries: usize,
    pub timeout: Duration,
}

impl Default for MembershipFetchLimits {
    fn default() -> Self {
        Self {
            max_pages: 10,
            max_input_bytes: MEMBERSHIP_MAX_INPUT_BYTES,
            max_member_entries: 2000,
            timeout: MAX_ACQUISITION_TIMEOUT,
        }
    }
}

impl MembershipFetchLimits {
    fn validate(&self) -> Result<(), MembershipSyncError> {
        if !(1..=1000).contains(&self.max_pages)
            || !(1..=MEMBERSHIP_MAX_INPUT_BYTES).contains(&self.max_input_bytes)
            || !(1..=200_000).contains(&self.max_member_entries)
            || self.timeout.is_zero()
            || self.timeout > MAX_ACQUISITION_TIMEOUT
        {
            return Err(MembershipSyncError::Configuration);
        }
        Ok(())
    }
}

/// One exact configured workspace/channel/viewer allowlist. Reordered viewers
/// are equivalent; changing any mapped identity requires a new source.
/// Every acquisition fetches fresh evidence and binds it to that exact durable
/// attempt. Completed evidence is never cached for a subsequent claim.
/// The privacy shape a membership target may have. The default is a public
/// channel. A private channel is accepted only when a caller explicitly selects
/// `AdmittedPrivateGroup` for an owner-admitted target. Every other shape is
/// rejected under either value, so a public target never accepts a private shape.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ChannelPrivacy {
    #[default]
    PublicChannel,
    AdmittedPrivateGroup,
}

pub struct SlackMembershipSource {
    fingerprint: [u8; 32],
    limits: MembershipFetchLimits,
    transport: Arc<dyn MembershipHttpTransport>,
    directory_evidence: Option<Arc<VerifiedWorkspaceDirectoryEvidence>>,
    directory_progress: Mutex<Option<DirectoryProgress>>,
    channel_privacy: ChannelPrivacy,
}

#[derive(Clone, Copy)]
enum DirectoryStage {
    Auth,
    InitialChannel,
    Members,
    FinalChannel,
}

/// Bounded transient pagination for ONE exact unconsumed durable claim. It is
/// never reused by a new claim, stored as authority, or published page by page.
struct DirectoryProgress {
    attempt: MembershipAttempt,
    stage: DirectoryStage,
    budget: AcquisitionBudget,
    bot_user: Option<String>,
    cursor: Option<String>,
    cursors: BTreeSet<String>,
    members: BTreeSet<String>,
    pages: u32,
}

impl DirectoryProgress {
    fn matches(&self, attempt: &MembershipAttempt) -> bool {
        self.attempt.run_id == attempt.run_id
            && self.attempt.revision == attempt.revision
            && self.attempt.fence == attempt.fence
            && self.attempt.observed_at == attempt.observed_at
            && self.attempt.fresh_until == attempt.fresh_until
            && self.attempt.scope.fingerprint().ok() == attempt.scope.fingerprint().ok()
    }
}

struct AcquisitionBudget {
    input_bytes: usize,
    deadline: Instant,
}

impl AcquisitionBudget {
    fn check_deadline(&self) -> Result<(), MembershipSyncError> {
        if Instant::now() >= self.deadline {
            Err(MembershipSyncError::Unavailable)
        } else {
            Ok(())
        }
    }
}

impl fmt::Debug for SlackMembershipSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SlackMembershipSource")
            .field("limits", &self.limits)
            .finish_non_exhaustive()
    }
}

impl SlackMembershipSource {
    pub fn with_transport(
        scope: &MembershipScope,
        limits: MembershipFetchLimits,
        transport: Arc<dyn MembershipHttpTransport>,
    ) -> Result<Self, MembershipSyncError> {
        let fingerprint = scope.fingerprint()?;
        if let Some(binding) = transport.budget_scope()
            && (binding.workspace_id() != scope.workspace_id
                || binding.team_id() != scope.slack_team_id)
        {
            return Err(MembershipSyncError::ScopeRejected);
        }
        limits.validate()?;
        Ok(Self {
            fingerprint,
            limits,
            transport,
            directory_evidence: None,
            directory_progress: Mutex::new(None),
            channel_privacy: ChannelPrivacy::PublicChannel,
        })
    }

    /// Explicit opt-in for one owner-admitted private group. Never call this for
    /// a public target. Without it the source keeps the public-channel rules.
    pub fn with_channel_privacy(mut self, privacy: ChannelPrivacy) -> Self {
        self.channel_privacy = privacy;
        self
    }

    /// Explicit opt-in: only a full DB-verified directory proof may replace
    /// per-viewer users.info. A budgetless or differently bound transport is
    /// refused before any HTTP. Use the resumable directory coordinator, not
    /// legacy synchronize_membership (which consumes a claim on deferral).
    pub fn with_directory_evidence(
        scope: &MembershipScope,
        limits: MembershipFetchLimits,
        transport: Arc<dyn MembershipHttpTransport>,
        evidence: Arc<VerifiedWorkspaceDirectoryEvidence>,
    ) -> Result<Self, MembershipSyncError> {
        if transport.budget_scope().is_none() {
            return Err(MembershipSyncError::Configuration);
        }
        evidence.validate_scope(scope, archive_core::chrono::Utc::now())?;
        let mut source = Self::with_transport(scope, limits, transport)?;
        source.directory_evidence = Some(evidence);
        Ok(source)
    }

    /// At most ONE successful HTTP request/page per invocation. A local yield
    /// is Deferred(now); a shared budget/429 yields its actual wait. Neither
    /// sleeps nor reserves a future slot. Partial membership never escapes.
    async fn acquire_directory_step(
        &self,
        attempt: &MembershipAttempt,
        evidence: &VerifiedWorkspaceDirectoryEvidence,
    ) -> Result<CompleteMembershipSnapshot, MembershipSyncError> {
        evidence.validate_scope(&attempt.scope, archive_core::chrono::Utc::now())?;
        let mut pending = self.directory_progress.lock().await;
        if pending.is_none() {
            *pending = Some(DirectoryProgress {
                attempt: attempt.clone(),
                stage: DirectoryStage::Auth,
                budget: AcquisitionBudget {
                    input_bytes: 0,
                    deadline: Instant::now() + self.limits.timeout,
                },
                bot_user: None,
                cursor: None,
                cursors: BTreeSet::new(),
                members: BTreeSet::new(),
                pages: 0,
            });
        }
        let progress = pending.as_mut().ok_or(MembershipSyncError::StaleAttempt)?;
        if !progress.matches(attempt) {
            return Err(MembershipSyncError::StaleAttempt);
        }
        progress.budget.check_deadline()?;
        let request = match progress.stage {
            DirectoryStage::Auth => MembershipRequest::AuthTest,
            DirectoryStage::InitialChannel | DirectoryStage::FinalChannel => {
                MembershipRequest::ConversationInfo {
                    channel_id: attempt.scope.slack_channel_id.clone(),
                }
            }
            DirectoryStage::Members => {
                if progress.pages >= self.limits.max_pages {
                    return Err(MembershipSyncError::Incomplete);
                }
                MembershipRequest::ConversationMembers {
                    channel_id: attempt.scope.slack_channel_id.clone(),
                    cursor: progress.cursor.clone(),
                }
            }
        };
        let response = tokio::time::timeout_at(
            progress.budget.deadline,
            self.request(request, &mut progress.budget),
        )
        .await
        .map_err(|_| MembershipSyncError::Unavailable)??;
        match progress.stage {
            DirectoryStage::Auth => {
                if required_string(&response, "team_id")? != attempt.scope.slack_team_id
                    || !valid_slack_id(required_string(&response, "bot_id")?, b"B")
                    || !valid_slack_id(required_string(&response, "user_id")?, b"UW")
                    || response
                        .get("is_enterprise_install")
                        .is_some_and(|v| v.as_bool() != Some(false))
                {
                    return Err(MembershipSyncError::Blocked);
                }
                progress.bot_user = Some(required_string(&response, "user_id")?.to_owned());
                progress.stage = DirectoryStage::InitialChannel;
            }
            DirectoryStage::InitialChannel => {
                if validate_channel_metadata(&attempt.scope, &response, true, self.channel_privacy)?
                {
                    return Err(MembershipSyncError::Blocked);
                }
                progress.stage = DirectoryStage::Members;
            }
            DirectoryStage::Members => {
                let entries = response
                    .get("members")
                    .and_then(Value::as_array)
                    .ok_or(MembershipSyncError::Incomplete)?;
                if entries.len() > MEMBERSHIP_PAGE_SIZE {
                    return Err(MembershipSyncError::Incomplete);
                }
                let next = response
                    .get("response_metadata")
                    .and_then(|m| m.get("next_cursor"))
                    .and_then(Value::as_str)
                    .ok_or(MembershipSyncError::Incomplete)?;
                if response
                    .get("is_limited")
                    .is_some_and(|v| v.as_bool() != Some(false))
                    || response
                        .get("has_more")
                        .is_some_and(|v| v.as_bool() != Some(!next.is_empty()))
                    || response
                        .get("warning")
                        .is_some_and(|v| v.as_str() != Some(""))
                    || response
                        .get("response_metadata")
                        .and_then(|m| m.get("warnings"))
                        .is_some_and(|v| v.as_array().is_none_or(|warnings| !warnings.is_empty()))
                {
                    return Err(MembershipSyncError::Incomplete);
                }
                if !next.is_empty() && (!valid_cursor(next) || progress.cursors.contains(next)) {
                    return Err(MembershipSyncError::Incomplete);
                }
                for entry in entries {
                    let id = entry.as_str().ok_or(MembershipSyncError::Incomplete)?;
                    if !valid_slack_id(id, b"UW")
                        || !progress.members.insert(id.to_owned())
                        || progress.members.len() > self.limits.max_member_entries
                    {
                        return Err(MembershipSyncError::Incomplete);
                    }
                }
                progress.pages += 1;
                if next.is_empty() {
                    if progress
                        .bot_user
                        .as_ref()
                        .is_none_or(|id| !progress.members.contains(id))
                    {
                        return Err(MembershipSyncError::Blocked);
                    }
                    progress.stage = DirectoryStage::FinalChannel;
                    progress.cursor = None;
                } else {
                    progress.cursors.insert(next.to_owned());
                    progress.cursor = Some(next.to_owned());
                }
            }
            DirectoryStage::FinalChannel => {
                if validate_channel_metadata(&attempt.scope, &response, true, self.channel_privacy)?
                {
                    return Err(MembershipSyncError::Blocked);
                }
                evidence.validate_scope(&attempt.scope, archive_core::chrono::Utc::now())?;
                let active = attempt
                    .scope
                    .viewers
                    .iter()
                    .filter(|v| progress.members.contains(&v.slack_user_id))
                    .map(|v| v.slack_user_id.clone())
                    .collect();
                let snapshot = CompleteMembershipSnapshot::from_directory(
                    attempt,
                    evidence,
                    active,
                    progress.pages,
                )?;
                *pending = None;
                return Ok(snapshot);
            }
        }
        progress.budget.check_deadline()?;
        Err(MembershipSyncError::Deferred {
            retry_at: archive_core::chrono::Utc::now(),
        })
    }

    async fn request(
        &self,
        request: MembershipRequest,
        budget: &mut AcquisitionBudget,
    ) -> Result<Value, MembershipSyncError> {
        budget.check_deadline()?;
        request.validate()?;
        let response = self.transport.execute(request).await?;
        budget.check_deadline()?;
        match response.status {
            429 => return Err(rate_limited(response.retry_after_seconds)),
            401 | 403 => return Err(MembershipSyncError::Blocked),
            200..=299 => {}
            _ => return Err(MembershipSyncError::Unavailable),
        }
        budget.input_bytes = budget
            .input_bytes
            .checked_add(response.body.len())
            .ok_or(MembershipSyncError::Incomplete)?;
        if budget.input_bytes > self.limits.max_input_bytes {
            return Err(MembershipSyncError::Incomplete);
        }
        let value: Value =
            serde_json::from_slice(&response.body).map_err(|_| MembershipSyncError::Incomplete)?;
        match value.get("ok").and_then(Value::as_bool) {
            Some(true) => Ok(value),
            Some(false) => {
                let error = value
                    .get("error")
                    .and_then(Value::as_str)
                    .ok_or(MembershipSyncError::Incomplete)?;
                Err(match error {
                    "ratelimited" => rate_limited(response.retry_after_seconds),
                    "invalid_auth"
                    | "not_authed"
                    | "token_expired"
                    | "token_revoked"
                    | "account_inactive"
                    | "missing_scope"
                    | "not_allowed_token_type"
                    | "channel_not_found"
                    | "channel_is_limited_access"
                    | "not_in_channel"
                    | "no_permission"
                    | "access_denied"
                    | "team_access_not_granted"
                    | "user_not_found"
                    | "user_not_visible"
                    | "org_login_required"
                    | "restricted_action"
                    | "ekm_access_denied" => MembershipSyncError::Blocked,
                    "invalid_cursor" => MembershipSyncError::Incomplete,
                    _ => MembershipSyncError::Unavailable,
                })
            }
            None => Err(MembershipSyncError::Incomplete),
        }
    }

    async fn channel_archived(
        &self,
        scope: &MembershipScope,
        budget: &mut AcquisitionBudget,
    ) -> Result<bool, MembershipSyncError> {
        let response = self
            .request(
                MembershipRequest::ConversationInfo {
                    channel_id: scope.slack_channel_id.clone(),
                },
                budget,
            )
            .await?;
        validate_channel_metadata(scope, &response, false, self.channel_privacy)
    }

    async fn acquire_complete(
        &self,
        attempt: &MembershipAttempt,
        deadline: Instant,
    ) -> Result<CompleteMembershipSnapshot, MembershipSyncError> {
        let scope = &attempt.scope;
        let mut budget = AcquisitionBudget {
            input_bytes: 0,
            deadline,
        };
        let auth = self
            .request(MembershipRequest::AuthTest, &mut budget)
            .await?;
        if required_string(&auth, "team_id")? != scope.slack_team_id {
            return Err(MembershipSyncError::Blocked);
        }
        if self.channel_archived(scope, &mut budget).await? {
            return CompleteMembershipSnapshot::new(attempt, BTreeSet::new(), 0);
        }
        let mut cursor = None;
        let mut seen_cursors = BTreeSet::new();
        let mut members = BTreeSet::new();
        let mut pages = 0;
        loop {
            if pages >= self.limits.max_pages {
                return Err(MembershipSyncError::Incomplete);
            }
            let page = self
                .request(
                    MembershipRequest::ConversationMembers {
                        channel_id: scope.slack_channel_id.clone(),
                        cursor: cursor.clone(),
                    },
                    &mut budget,
                )
                .await?;
            pages += 1;
            let entries = page
                .get("members")
                .and_then(Value::as_array)
                .ok_or(MembershipSyncError::Incomplete)?;
            if entries.len() > MEMBERSHIP_PAGE_SIZE {
                return Err(MembershipSyncError::Incomplete);
            }
            for entry in entries {
                let id = entry.as_str().ok_or(MembershipSyncError::Incomplete)?;
                if !valid_slack_id(id, b"UW")
                    || !members.insert(id.to_owned())
                    || members.len() > self.limits.max_member_entries
                {
                    return Err(MembershipSyncError::Incomplete);
                }
            }
            let next = page
                .get("response_metadata")
                .and_then(|value| value.get("next_cursor"))
                .and_then(Value::as_str)
                .ok_or(MembershipSyncError::Incomplete)?;
            if let Some(limited) = page.get("is_limited")
                && limited.as_bool() != Some(false)
            {
                return Err(MembershipSyncError::Incomplete);
            }
            if let Some(has_more) = page.get("has_more")
                && has_more.as_bool() != Some(!next.is_empty())
            {
                return Err(MembershipSyncError::Incomplete);
            }
            if next.is_empty() {
                break;
            }
            if !valid_cursor(next) || !seen_cursors.insert(next.to_owned()) {
                return Err(MembershipSyncError::Incomplete);
            }
            cursor = Some(next.to_owned());
        }
        let mut active_users = BTreeSet::new();
        for viewer in &scope.viewers {
            if !members.contains(&viewer.slack_user_id) {
                continue;
            }
            let response = self
                .request(
                    MembershipRequest::UserInfo {
                        user_id: viewer.slack_user_id.clone(),
                    },
                    &mut budget,
                )
                .await?;
            let user = response
                .get("user")
                .filter(|value| value.is_object())
                .ok_or(MembershipSyncError::Incomplete)?;
            if required_string(user, "id")? != viewer.slack_user_id
                || required_string(user, "team_id")? != scope.slack_team_id
            {
                return Err(MembershipSyncError::Blocked);
            }
            let deleted = required_bool(user, "deleted")?;
            let bot = required_bool(user, "is_bot")?;
            let app = required_bool(user, "is_app_user")?;
            if !deleted && !bot && !app {
                active_users.insert(viewer.slack_user_id.clone());
            }
        }
        if self.channel_archived(scope, &mut budget).await? {
            active_users.clear();
        }
        CompleteMembershipSnapshot::new(attempt, active_users, pages)
    }
}

#[async_trait]
impl MembershipSource for SlackMembershipSource {
    async fn acquire(
        &self,
        attempt: &MembershipAttempt,
    ) -> Result<CompleteMembershipSnapshot, MembershipSyncError> {
        let scope = &attempt.scope;
        if scope.fingerprint()? != self.fingerprint {
            return Err(MembershipSyncError::ScopeRejected);
        }
        if attempt.revision.is_nil()
            || attempt.run_id.is_nil()
            || attempt.fence <= 0
            || attempt.observed_at >= attempt.fresh_until
        {
            return Err(MembershipSyncError::ScopeRejected);
        }
        if let Some(evidence) = &self.directory_evidence {
            return self.acquire_directory_step(attempt, evidence).await;
        }
        let deadline = Instant::now() + self.limits.timeout;
        let result = tokio::time::timeout_at(deadline, self.acquire_complete(attempt, deadline))
            .await
            .map_err(|_| MembershipSyncError::Unavailable)?;
        // Also reject an immediately-ready fake/CPU-heavy parse that consumed
        // the deadline without yielding back to Tokio's timeout future.
        if Instant::now() >= deadline {
            return Err(MembershipSyncError::Unavailable);
        }
        result
    }
}

fn validate_channel_metadata(
    scope: &MembershipScope,
    response: &Value,
    require_member: bool,
    privacy: ChannelPrivacy,
) -> Result<bool, MembershipSyncError> {
    let channel = response
        .get("channel")
        .filter(|value| value.is_object())
        .ok_or(MembershipSyncError::Incomplete)?;
    if required_string(channel, "id")? != scope.slack_channel_id
        || required_string(channel, "context_team_id")? != scope.slack_team_id
    {
        return Err(MembershipSyncError::Blocked);
    }
    let is_channel = required_bool(channel, "is_channel")?;
    let is_group = required_bool(channel, "is_group")?;
    let is_private = required_bool(channel, "is_private")?;
    let mut prohibited = false;
    for name in [
        "is_im",
        "is_mpim",
        "is_shared",
        "is_org_shared",
        "is_ext_shared",
    ] {
        prohibited |= required_bool(channel, name)?;
    }
    // The shape must match the admission for this exact target. A public target
    // never accepts a private shape, and a private channel (exactly one of
    // is_channel / is_group, with is_private) is accepted only under
    // AdmittedPrivateGroup, which never accepts a public-channel shape.
    let shape_matches = match privacy {
        ChannelPrivacy::PublicChannel => is_channel && !is_group && !is_private,
        ChannelPrivacy::AdmittedPrivateGroup => is_channel != is_group && is_private,
    };
    let archived = required_bool(channel, "is_archived")?;
    if require_member {
        prohibited |= !required_bool(channel, "is_member")?;
        prohibited |= channel
            .get("is_pending_ext_shared")
            .is_some_and(|v| v.as_bool() != Some(false));
        if response
            .get("warning")
            .is_some_and(|v| v.as_str() != Some(""))
        {
            return Err(MembershipSyncError::Incomplete);
        }
        if response
            .get("response_metadata")
            .and_then(|m| m.get("warnings"))
            .is_some_and(|v| v.as_array().is_none_or(|warnings| !warnings.is_empty()))
        {
            return Err(MembershipSyncError::Incomplete);
        }
    }
    if !shape_matches || prohibited {
        return Err(MembershipSyncError::Blocked);
    }
    Ok(archived)
}

fn rate_limited(seconds: Option<u32>) -> MembershipSyncError {
    seconds
        .map(|retry_after_seconds| MembershipSyncError::RateLimited {
            retry_after_seconds,
        })
        .unwrap_or(MembershipSyncError::Incomplete)
}

fn budget_membership_error(error: BudgetGateError) -> MembershipSyncError {
    match error {
        BudgetGateError::Deferred(wait) => match u32::try_from(duration_seconds_ceil(wait)) {
            Ok(retry_after_seconds) => MembershipSyncError::RateLimited {
                retry_after_seconds,
            },
            Err(_) => MembershipSyncError::Blocked,
        },
        BudgetGateError::Blocked => MembershipSyncError::Blocked,
        BudgetGateError::Unavailable => MembershipSyncError::Unavailable,
    }
}

fn required_string<'a>(value: &'a Value, field: &str) -> Result<&'a str, MembershipSyncError> {
    value
        .get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or(MembershipSyncError::Incomplete)
}

fn required_bool(value: &Value, field: &str) -> Result<bool, MembershipSyncError> {
    value
        .get(field)
        .and_then(Value::as_bool)
        .ok_or(MembershipSyncError::Incomplete)
}

fn valid_cursor(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_CURSOR_BYTES
        && value.bytes().all(|byte| byte.is_ascii_graphic())
}

#[cfg(test)]
mod channel_privacy_tests {
    use super::*;
    use serde_json::json;
    use uuid::Uuid;

    const TEAM: &str = "T0000000001";
    const CHANNEL: &str = "C0000000001";

    fn scope() -> MembershipScope {
        MembershipScope {
            workspace_id: Uuid::from_u128(1),
            slack_team_id: TEAM.into(),
            channel_id: Uuid::from_u128(2),
            slack_channel_id: CHANNEL.into(),
            viewers: Vec::new(),
        }
    }

    /// Synthetic conversations.info response. `overrides` replaces single flags.
    fn response(overrides: &[(&str, Value)]) -> Value {
        let mut channel = json!({
            "id": CHANNEL,
            "context_team_id": TEAM,
            "is_channel": true,
            "is_group": false,
            "is_private": false,
            "is_im": false,
            "is_mpim": false,
            "is_shared": false,
            "is_org_shared": false,
            "is_ext_shared": false,
            "is_archived": false,
            "is_member": true,
        });
        for (name, value) in overrides {
            channel[*name] = value.clone();
        }
        json!({ "ok": true, "channel": channel })
    }

    fn private_group() -> Vec<(&'static str, Value)> {
        vec![
            ("is_channel", json!(false)),
            ("is_group", json!(true)),
            ("is_private", json!(true)),
        ]
    }

    #[test]
    fn public_channel_shape_is_accepted_only_under_the_public_rule() {
        let ok = response(&[]);
        assert_eq!(
            validate_channel_metadata(&scope(), &ok, true, ChannelPrivacy::PublicChannel),
            Ok(false)
        );
        // An admitted private group is never accepted as a public channel.
        assert_eq!(
            validate_channel_metadata(
                &scope(),
                &response(&[("is_channel", json!(false))]),
                true,
                ChannelPrivacy::PublicChannel
            ),
            Err(MembershipSyncError::Blocked)
        );
        // A public-looking channel that carries the private marker stays rejected.
        assert_eq!(
            validate_channel_metadata(
                &scope(),
                &response(&[("is_private", json!(true))]),
                true,
                ChannelPrivacy::PublicChannel
            ),
            Err(MembershipSyncError::Blocked)
        );
    }

    #[test]
    fn private_group_shape_is_rejected_by_default() {
        let private = response(&private_group());
        assert_eq!(
            validate_channel_metadata(&scope(), &private, true, ChannelPrivacy::PublicChannel),
            Err(MembershipSyncError::Blocked)
        );
        assert_eq!(ChannelPrivacy::default(), ChannelPrivacy::PublicChannel);
    }

    #[test]
    fn private_group_is_accepted_only_under_the_explicit_admission() {
        let private = response(&private_group());
        assert_eq!(
            validate_channel_metadata(
                &scope(),
                &private,
                true,
                ChannelPrivacy::AdmittedPrivateGroup
            ),
            Ok(false)
        );
        // Archived is reported to the caller exactly as for a public channel.
        let mut archived = private_group();
        archived.push(("is_archived", json!(true)));
        assert_eq!(
            validate_channel_metadata(
                &scope(),
                &response(&archived),
                false,
                ChannelPrivacy::AdmittedPrivateGroup
            ),
            Ok(true)
        );
    }

    #[test]
    fn admitted_private_group_rejects_every_contradictory_or_unsafe_flag() {
        let cases: Vec<Vec<(&str, Value)>> = vec![
            // Channel and group markers together.
            vec![("is_channel", json!(true))],
            // Group without the private marker, and the reverse.
            vec![("is_private", json!(false))],
            vec![("is_group", json!(false))],
            // Direct or multi-party message shapes.
            vec![("is_im", json!(true))],
            vec![("is_mpim", json!(true))],
            // Shared, org-shared or externally shared.
            vec![("is_shared", json!(true))],
            vec![("is_org_shared", json!(true))],
            vec![("is_ext_shared", json!(true))],
            // The bot is not a member.
            vec![("is_member", json!(false))],
        ];
        for overrides in cases {
            let mut flags = private_group();
            flags.extend(overrides.clone());
            assert_eq!(
                validate_channel_metadata(
                    &scope(),
                    &response(&flags),
                    true,
                    ChannelPrivacy::AdmittedPrivateGroup
                ),
                Err(MembershipSyncError::Blocked),
                "accepted contradictory private shape {overrides:?}"
            );
        }
    }

    #[test]
    fn private_and_public_flags_must_be_present() {
        let mut missing = response(&private_group());
        missing["channel"]
            .as_object_mut()
            .unwrap()
            .remove("is_private");
        assert_eq!(
            validate_channel_metadata(
                &scope(),
                &missing,
                true,
                ChannelPrivacy::AdmittedPrivateGroup
            ),
            Err(MembershipSyncError::Incomplete)
        );
        let mut missing_group = response(&[]);
        missing_group["channel"]
            .as_object_mut()
            .unwrap()
            .remove("is_group");
        assert_eq!(
            validate_channel_metadata(
                &scope(),
                &missing_group,
                true,
                ChannelPrivacy::PublicChannel
            ),
            Err(MembershipSyncError::Incomplete)
        );
    }

    #[test]
    fn a_different_channel_or_team_is_blocked_under_either_privacy() {
        let mut other_team = response(&private_group());
        other_team["channel"]["context_team_id"] = json!("T0000000002");
        let mut other_channel = response(&private_group());
        other_channel["channel"]["id"] = json!("C0000000002");
        for privacy in [
            ChannelPrivacy::PublicChannel,
            ChannelPrivacy::AdmittedPrivateGroup,
        ] {
            assert_eq!(
                validate_channel_metadata(&scope(), &other_team, true, privacy),
                Err(MembershipSyncError::Blocked)
            );
            assert_eq!(
                validate_channel_metadata(&scope(), &other_channel, true, privacy),
                Err(MembershipSyncError::Blocked)
            );
        }
    }

    /// The shape Slack actually returns for a private channel: is_channel and
    /// is_private, never is_group.
    fn private_channel() -> Vec<(&'static str, Value)> {
        vec![
            ("is_channel", json!(true)),
            ("is_group", json!(false)),
            ("is_private", json!(true)),
        ]
    }

    #[test]
    fn private_channel_is_accepted_only_under_the_explicit_admission() {
        let channel = response(&private_channel());
        assert_eq!(
            validate_channel_metadata(
                &scope(),
                &channel,
                true,
                ChannelPrivacy::AdmittedPrivateGroup
            ),
            Ok(false)
        );
        assert_eq!(
            validate_channel_metadata(&scope(), &channel, true, ChannelPrivacy::PublicChannel),
            Err(MembershipSyncError::Blocked)
        );
    }

    #[test]
    fn private_channel_admission_rejects_both_or_neither_marker_and_unsafe_flags() {
        let cases: Vec<Vec<(&str, Value)>> = vec![
            // Channel and group markers together, and neither marker.
            vec![("is_group", json!(true))],
            vec![("is_channel", json!(false)), ("is_group", json!(false))],
            // Without the private marker, the shape is public.
            vec![("is_private", json!(false))],
            // Direct or multi-party message shapes.
            vec![("is_im", json!(true))],
            vec![("is_mpim", json!(true))],
            // Shared, org-shared or externally shared.
            vec![("is_shared", json!(true))],
            vec![("is_org_shared", json!(true))],
            vec![("is_ext_shared", json!(true))],
            // The bot is not a member.
            vec![("is_member", json!(false))],
        ];
        for overrides in cases {
            let mut flags = private_channel();
            flags.extend(overrides.clone());
            assert_eq!(
                validate_channel_metadata(
                    &scope(),
                    &response(&flags),
                    true,
                    ChannelPrivacy::AdmittedPrivateGroup
                ),
                Err(MembershipSyncError::Blocked),
                "accepted contradictory private shape {overrides:?}"
            );
        }
    }
}
