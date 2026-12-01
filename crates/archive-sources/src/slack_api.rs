use std::{
    collections::BTreeMap,
    fmt,
    sync::{Arc, Mutex, OnceLock, Weak},
    time::Duration,
};

use archive_core::slack_budget::{
    BudgetDecision, SlackMethod, SlackMethodPolicy, SlackRequestBudget,
};
use archive_core::{SlackTs, normalize_identifier};
use async_trait::async_trait;
use reqwest::{Client, Method, StatusCode, Url};
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::slack_http;
use crate::transport::{SlackSource, SourceError, SourcePage, SourceRequest, SourceRequestKind};

pub const SLACK_API_BASE_URL: &str = "https://slack.com/api/";
pub const APPROVED_WORKSPACE_SLUG: &str = "skk-from2024";
pub const APPROVED_CHANNEL_ID: &str = "C073XQXCZU6";
pub const SLACK_DEFAULT_PAGE_LIMIT: u32 = 100;
pub const SLACK_MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SlackConfigError {
    InvalidToken,
    InvalidWorkspace,
    InvalidTeam,
    InvalidChannel,
    InvalidEndpoint,
}

impl fmt::Display for SlackConfigError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::InvalidToken => "Slack token configuration is invalid",
            Self::InvalidWorkspace => "Slack workspace configuration is invalid",
            Self::InvalidTeam => "Slack team configuration is invalid",
            Self::InvalidChannel => "Slack channel configuration is invalid",
            Self::InvalidEndpoint => "Slack API endpoint configuration is invalid",
        })
    }
}

impl std::error::Error for SlackConfigError {}

/// Opaque token wrapper with a deliberately redacted Debug implementation.
#[derive(Clone)]
pub struct SlackToken(String);

impl SlackToken {
    pub fn from_secret(value: impl Into<String>) -> Result<Self, SlackConfigError> {
        let value = value.into();
        if value.is_empty()
            || value.len() > 4_096
            || !value.is_ascii()
            || value.chars().any(char::is_whitespace)
        {
            return Err(SlackConfigError::InvalidToken);
        }
        Ok(Self(value))
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SlackToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("SlackToken(REDACTED)")
    }
}

/// Whether this single-channel target may be a private group. The default is
/// `Denied`, and a private group is admitted only when a caller sets `Allowed`
/// explicitly. Public channels are admitted in both states.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PrivateChannelAdmission {
    #[default]
    Denied,
    Allowed,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SlackApiConfig {
    pub workspace_slug: String,
    pub expected_team_id: String,
    pub allowed_channel_id: String,
    pub private_channel: PrivateChannelAdmission,
}

impl SlackApiConfig {
    pub fn new(
        workspace_slug: impl Into<String>,
        expected_team_id: impl Into<String>,
        allowed_channel_id: impl Into<String>,
    ) -> Result<Self, SlackConfigError> {
        let config = Self {
            workspace_slug: workspace_slug.into(),
            expected_team_id: expected_team_id.into(),
            allowed_channel_id: allowed_channel_id.into(),
            private_channel: PrivateChannelAdmission::Denied,
        };
        config.validate()?;
        Ok(config)
    }

    pub fn approved(expected_team_id: impl Into<String>) -> Result<Self, SlackConfigError> {
        Self::new(
            APPROVED_WORKSPACE_SLUG,
            expected_team_id,
            APPROVED_CHANNEL_ID,
        )
    }

    /// Set the private-group admission for this target. Callers that do not
    /// call this keep the `Denied` default.
    pub fn with_private_channel_admission(mut self, admission: PrivateChannelAdmission) -> Self {
        self.private_channel = admission;
        self
    }

    fn validate(&self) -> Result<(), SlackConfigError> {
        if normalize_identifier(&self.workspace_slug)
            .map(|normalized| normalized != self.workspace_slug)
            .unwrap_or(true)
        {
            return Err(SlackConfigError::InvalidWorkspace);
        }
        if normalize_identifier(&self.expected_team_id)
            .map(|normalized| normalized != self.expected_team_id)
            .unwrap_or(true)
        {
            return Err(SlackConfigError::InvalidTeam);
        }
        if normalize_identifier(&self.allowed_channel_id)
            .map(|normalized| normalized != self.allowed_channel_id)
            .unwrap_or(true)
        {
            return Err(SlackConfigError::InvalidChannel);
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SlackAuthIdentity {
    pub workspace_slug: String,
    pub team_id: String,
    pub team_name: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SlackConversationInfo {
    pub channel_id: String,
    pub channel_name: Option<String>,
    pub is_private: bool,
    pub is_im: bool,
    pub is_mpim: bool,
    pub is_channel: bool,
    pub is_member: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SlackProbeResult {
    pub auth: SlackAuthIdentity,
    pub conversation: SlackConversationInfo,
}

#[derive(Clone)]
pub struct SlackWebApiSource {
    client: Client,
    token: SlackToken,
    config: SlackApiConfig,
    base_url: Url,
    preflighted: bool,
    budget: Option<BudgetBinding>,
}

/// The HTTP client of [`SlackWebApiSource`]. Clones share one connection pool,
/// so a long-running worker keeps one value and hands it to every source it
/// makes; the token is attached per request and is not held here.
#[derive(Clone, Debug)]
pub struct SlackHttpClient(Client);

impl SlackHttpClient {
    pub fn new() -> Result<Self, SlackConfigError> {
        Self::with_connect_timeout(slack_http::CONNECT_TIMEOUT)
    }

    fn with_connect_timeout(connect_timeout: Duration) -> Result<Self, SlackConfigError> {
        slack_http::client_builder(connect_timeout)
            .build()
            .map(Self)
            .map_err(|_| SlackConfigError::InvalidEndpoint)
    }
}

struct SlackHttpResponse {
    body: Vec<u8>,
    retry_after_seconds: Option<u64>,
}

impl fmt::Debug for SlackWebApiSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SlackWebApiSource")
            .field("config", &self.config)
            .field("base_url", &self.base_url)
            .field("preflighted", &self.preflighted)
            .finish_non_exhaustive()
    }
}

impl SlackWebApiSource {
    pub fn new(token: SlackToken, config: SlackApiConfig) -> Result<Self, SlackConfigError> {
        Self::with_http_client(token, config, &SlackHttpClient::new()?)
    }

    /// Like [`Self::new`], reusing the connections of `http`.
    pub fn with_http_client(
        token: SlackToken,
        config: SlackApiConfig,
        http: &SlackHttpClient,
    ) -> Result<Self, SlackConfigError> {
        let base_url =
            Url::parse(SLACK_API_BASE_URL).map_err(|_| SlackConfigError::InvalidEndpoint)?;
        Self::with_base_url(token, config, base_url, http)
    }

    /// Construct a source for an explicitly loopback-only HTTP mock.  The
    /// production constructor never accepts an arbitrary endpoint, and this
    /// guard prevents a test URL from becoming a token-forwarding proxy.
    pub fn from_loopback_base_url(
        token: SlackToken,
        config: SlackApiConfig,
        base_url: impl AsRef<str>,
    ) -> Result<Self, SlackConfigError> {
        let base_url =
            Url::parse(base_url.as_ref()).map_err(|_| SlackConfigError::InvalidEndpoint)?;
        if base_url.scheme() != "http"
            || base_url.username() != ""
            || base_url.password().is_some()
            || base_url.query().is_some()
            || base_url.fragment().is_some()
            || !matches!(base_url.host_str(), Some("localhost" | "127.0.0.1" | "::1"))
            || base_url.port().is_none()
        {
            return Err(SlackConfigError::InvalidEndpoint);
        }
        Self::with_base_url(token, config, base_url, &SlackHttpClient::new()?)
    }

    fn with_base_url(
        token: SlackToken,
        config: SlackApiConfig,
        base_url: Url,
        http: &SlackHttpClient,
    ) -> Result<Self, SlackConfigError> {
        config.validate()?;
        if !base_url.as_str().ends_with('/') {
            return Err(SlackConfigError::InvalidEndpoint);
        }
        Ok(Self {
            client: http.0.clone(),
            token,
            config,
            base_url,
            preflighted: false,
            budget: None,
        })
    }

    /// New multi-target runtimes must explicitly inject the shared durable budget.
    /// Existing constructors remain unbudgeted solely for legacy/test compatibility.
    pub fn with_budget(
        mut self,
        budget: Arc<dyn SlackRequestBudget>,
        policy: SlackMethodPolicy,
    ) -> Result<Self, SlackConfigError> {
        if budget.scope().team_id() != self.config.expected_team_id {
            return Err(SlackConfigError::InvalidTeam);
        }
        self.budget = Some(BudgetBinding::new(budget, policy));
        self.preflighted = false;
        Ok(self)
    }

    pub fn config(&self) -> &SlackApiConfig {
        &self.config
    }

    pub fn is_preflighted(&self) -> bool {
        self.preflighted
    }

    /// Run `auth.test` and `conversations.info` before any history/replies
    /// request.  Both the configured team ID and workspace URL slug are checked;
    /// neither is inferred from a channel name or token.
    pub async fn probe(&mut self) -> Result<SlackProbeResult, SourceError> {
        self.preflighted = false;
        let auth = self.auth_test().await?;
        let conversation = self.conversations_info().await?;
        self.preflighted = true;
        Ok(SlackProbeResult { auth, conversation })
    }

    async fn auth_test(&self) -> Result<SlackAuthIdentity, SourceError> {
        let response = self.request(Method::POST, "auth.test", &[]).await?;
        let value: Value = decode_json(&response.body)?;
        ensure_ok(&value, response.retry_after_seconds)?;
        let team_id = required_string(&value, "team_id")?;
        let url = required_string(&value, "url")?;
        let workspace_slug = workspace_slug_from_url(url)?;
        if team_id != self.config.expected_team_id || workspace_slug != self.config.workspace_slug {
            return Err(SourceError::WorkspaceMismatch);
        }
        Ok(SlackAuthIdentity {
            workspace_slug,
            team_id: team_id.to_owned(),
            team_name: value
                .get("team")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
        })
    }

    async fn conversations_info(&self) -> Result<SlackConversationInfo, SourceError> {
        let response = self
            .request(
                Method::GET,
                "conversations.info",
                &[("channel", self.config.allowed_channel_id.clone())],
            )
            .await?;
        let value: Value = decode_json(&response.body)?;
        ensure_ok(&value, response.retry_after_seconds)?;
        let channel = value
            .get("channel")
            .and_then(Value::as_object)
            .ok_or(SourceError::InvalidResponse)?;
        let channel_id = channel
            .get("id")
            .and_then(Value::as_str)
            .ok_or(SourceError::InvalidResponse)?;
        if channel_id != self.config.allowed_channel_id {
            return Err(SourceError::ChannelNotAllowed);
        }
        for team in [
            value.get("context_team_id"),
            channel.get("context_team_id"),
            channel.get("team_id"),
        ]
        .into_iter()
        .flatten()
        {
            let team = team
                .as_str()
                .filter(|team| !team.is_empty())
                .ok_or(SourceError::InvalidResponse)?;
            if team != self.config.expected_team_id {
                return Err(SourceError::WorkspaceMismatch);
            }
        }
        let is_private = required_bool(channel, "is_private")?;
        let is_im = required_bool(channel, "is_im")?;
        let is_mpim = required_bool(channel, "is_mpim")?;
        let is_channel = required_bool(channel, "is_channel")?;
        let is_group = required_bool(channel, "is_group")?;
        let is_member = required_bool(channel, "is_member")?;
        let mut prohibited = false;
        for flag in ["is_archived", "is_shared", "is_ext_shared", "is_org_shared"] {
            prohibited |= required_bool(channel, flag)?;
        }
        // Exact team context is required, not inferred from the token alone.
        let context = channel
            .get("context_team_id")
            .or_else(|| value.get("context_team_id"))
            .and_then(Value::as_str)
            .ok_or(SourceError::InvalidResponse)?;
        if context != self.config.expected_team_id {
            return Err(SourceError::WorkspaceMismatch);
        }
        // A public channel is `is_channel` and not a group. A private channel is
        // `is_private` with exactly one of `is_channel` / `is_group` (Slack reports
        // a private channel as `is_channel` and a legacy private group as
        // `is_group`). It is admitted only when this target was explicitly
        // configured for private access. Any contradictory or partial flag shape
        // is rejected.
        let public_shape = !is_private && !is_group && is_channel;
        let private_shape = is_private
            && is_channel != is_group
            && self.config.private_channel == PrivateChannelAdmission::Allowed;
        if is_im || is_mpim || !is_member || prohibited || !(public_shape || private_shape) {
            return Err(SourceError::ChannelNotAllowed);
        }
        Ok(SlackConversationInfo {
            channel_id: channel_id.to_owned(),
            channel_name: channel
                .get("name")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            is_private,
            is_im,
            is_mpim,
            is_channel,
            is_member,
        })
    }

    async fn request(
        &self,
        method: Method,
        endpoint: &str,
        query: &[(&str, String)],
    ) -> Result<SlackHttpResponse, SourceError> {
        let slack_method =
            SlackMethod::from_endpoint(endpoint).ok_or(SourceError::InvalidRequest)?;
        if let Some(budget) = &self.budget {
            budget
                .reserve(slack_method)
                .await
                .map_err(budget_source_error)?;
        }
        let url = self
            .base_url
            .join(endpoint)
            .map_err(|_| SourceError::InvalidResponse)?;
        let request = self
            .client
            .request(method, url)
            .bearer_auth(self.token.as_str())
            .query(query);
        let response = slack_http::send(request).await.map_err(transport_error)?;
        let status = response.status();
        if status == StatusCode::TOO_MANY_REQUESTS {
            if let Some(budget) = &self.budget {
                let wait = budget
                    .record_rate_limit(slack_method, response.headers())
                    .await
                    .map_err(budget_source_error)?;
                return Err(SourceError::RateLimited {
                    retry_after_seconds: duration_seconds_ceil(wait),
                });
            }
            return Err(rate_limit_error(response.headers()));
        }
        if !status.is_success() {
            return Err(SourceError::HttpFailure {
                status: status.as_u16(),
            });
        }
        if response
            .content_length()
            .is_some_and(|length| length > SLACK_MAX_RESPONSE_BYTES as u64)
        {
            return Err(SourceError::InputTooLarge);
        }
        let mut response = response;
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(transport_error)? {
            let next_len = body
                .len()
                .checked_add(chunk.len())
                .ok_or(SourceError::InputTooLarge)?;
            if next_len > SLACK_MAX_RESPONSE_BYTES {
                return Err(SourceError::InputTooLarge);
            }
            body.extend_from_slice(&chunk);
        }
        if let Some(budget) = &self.budget
            && let Some(wait) = budget
                .observe_json_rate_limit(slack_method, &body, response.headers())
                .await
                .map_err(budget_source_error)?
        {
            return Err(SourceError::RateLimited {
                retry_after_seconds: duration_seconds_ceil(wait),
            });
        }
        Ok(SlackHttpResponse {
            body,
            retry_after_seconds: retry_after_seconds(response.headers()),
        })
    }
}

/// Shared by every official source transport. Never sleeps or retains raw headers.
#[derive(Clone)]
pub(crate) struct BudgetBinding {
    budget: Arc<dyn SlackRequestBudget>,
    policy: SlackMethodPolicy,
    persistence: Arc<BudgetPersistence>,
}

const BUDGET_PERSISTENCE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_PENDING_BUDGETS: usize = 1024;
const MAX_PENDING_PERSISTENCE_TASKS: usize = 64;

#[derive(Clone, Copy)]
enum RateAction {
    Defer(Duration),
    Block,
}

impl RateAction {
    fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::Block, _) | (_, Self::Block) => Self::Block,
            (Self::Defer(a), Self::Defer(b)) => Self::Defer(a.max(b)),
        }
    }
}

#[derive(Clone, Copy, Default)]
struct PersistenceProgress {
    completed: u64,
    failed: bool,
}

struct PendingMethod {
    queued: Option<(u64, RateAction)>,
    requested: u64,
    progress: tokio::sync::watch::Sender<PersistenceProgress>,
}

#[derive(Default)]
struct PersistenceState {
    failed: bool,
    methods: BTreeMap<SlackMethod, PendingMethod>,
    epochs: [u64; 8],
}

#[derive(Default)]
struct BudgetPersistence {
    state: Mutex<PersistenceState>,
}

type BudgetRegistry = BTreeMap<usize, (Weak<dyn SlackRequestBudget>, Arc<BudgetPersistence>)>;

/// All bindings using the SAME Arc budget share at most one pending writer per
/// allowlisted method. The registry contains no credential/provider/raw data.
fn budget_persistence(budget: &Arc<dyn SlackRequestBudget>) -> Arc<BudgetPersistence> {
    static REGISTRY: OnceLock<Mutex<BudgetRegistry>> = OnceLock::new();
    let key = Arc::as_ptr(budget) as *const () as usize;
    if let Ok(mut registry) = REGISTRY.get_or_init(Mutex::default).lock() {
        registry.retain(|_, (budget, _)| budget.strong_count() != 0);
        if let Some((_, persistence)) = registry.get(&key) {
            return persistence.clone();
        }
        if registry.len() < MAX_PENDING_BUDGETS {
            let persistence = Arc::new(BudgetPersistence::default());
            registry.insert(key, (Arc::downgrade(budget), persistence.clone()));
            return persistence;
        }
    }
    // Capacity/poisoning must refuse requests, never fall back to unbudgeted HTTP.
    Arc::new(BudgetPersistence {
        state: Mutex::new(PersistenceState {
            failed: true,
            ..PersistenceState::default()
        }),
    })
}

fn persistence_permits() -> Arc<tokio::sync::Semaphore> {
    static PERMITS: OnceLock<Arc<tokio::sync::Semaphore>> = OnceLock::new();
    PERMITS
        .get_or_init(|| Arc::new(tokio::sync::Semaphore::new(MAX_PENDING_PERSISTENCE_TASKS)))
        .clone()
}

struct PersistenceTaskGuard {
    persistence: Arc<BudgetPersistence>,
    method: SlackMethod,
    armed: bool,
}

impl Drop for PersistenceTaskGuard {
    fn drop(&mut self) {
        if self.armed
            && let Ok(mut state) = self.persistence.state.lock()
        {
            state.failed = true;
            if let Some(pending) = state.methods.remove(&self.method) {
                pending.progress.send_replace(PersistenceProgress {
                    completed: pending.requested,
                    failed: true,
                });
            }
        }
    }
}

async fn persist_rate_actions(
    budget: Arc<dyn SlackRequestBudget>,
    mut guard: PersistenceTaskGuard,
    _permit: tokio::sync::OwnedSemaphorePermit,
) {
    loop {
        let queued = guard.persistence.state.lock().ok().and_then(|mut state| {
            state
                .methods
                .get_mut(&guard.method)
                .and_then(|pending| pending.queued.take())
        });
        let Some((version, action)) = queued else {
            return;
        };
        let result = tokio::time::timeout(BUDGET_PERSISTENCE_TIMEOUT, async {
            match action {
                RateAction::Defer(wait) => budget.defer(guard.method, wait).await,
                RateAction::Block => budget.block(guard.method).await,
            }
        })
        .await;
        let failed = !matches!(result, Ok(Ok(())));
        let finished = if let Ok(mut state) = guard.persistence.state.lock() {
            if failed {
                state.failed = true;
                if let Some(pending) = state.methods.remove(&guard.method) {
                    pending.progress.send_replace(PersistenceProgress {
                        completed: pending.requested,
                        failed: true,
                    });
                }
                true
            } else if let Some(pending) = state.methods.get_mut(&guard.method) {
                pending.progress.send_replace(PersistenceProgress {
                    completed: version,
                    failed: false,
                });
                let finished = pending.queued.is_none();
                if finished {
                    state.methods.remove(&guard.method);
                }
                finished
            } else {
                true
            }
        } else {
            return;
        };
        if finished {
            guard.armed = false;
            return;
        }
    }
}

async fn wait_persistence(
    mut progress: tokio::sync::watch::Receiver<PersistenceProgress>,
    version: u64,
) -> Result<(), BudgetGateError> {
    loop {
        let observed = *progress.borrow_and_update();
        if observed.failed {
            return Err(BudgetGateError::Unavailable);
        }
        if observed.completed >= version {
            return Ok(());
        }
        progress
            .changed()
            .await
            .map_err(|_| BudgetGateError::Unavailable)?;
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum BudgetGateError {
    Deferred(Duration),
    Blocked,
    Unavailable,
}

pub(crate) fn duration_seconds_ceil(wait: Duration) -> u64 {
    wait.as_secs()
        .saturating_add(u64::from(wait.subsec_nanos() != 0))
}

fn budget_source_error(error: BudgetGateError) -> SourceError {
    match error {
        BudgetGateError::Deferred(wait) => SourceError::RateLimited {
            retry_after_seconds: duration_seconds_ceil(wait),
        },
        BudgetGateError::Blocked => SourceError::ApiFailure,
        BudgetGateError::Unavailable => SourceError::TransportFailure,
    }
}

impl BudgetBinding {
    pub(crate) fn new(budget: Arc<dyn SlackRequestBudget>, policy: SlackMethodPolicy) -> Self {
        let persistence = budget_persistence(&budget);
        Self {
            budget,
            policy,
            persistence,
        }
    }

    pub(crate) fn team_id(&self) -> &str {
        self.budget.scope().team_id()
    }

    pub(crate) fn scope(&self) -> &archive_core::slack_budget::SlackBudgetScope {
        self.budget.scope()
    }

    pub(crate) async fn reserve(&self, method: SlackMethod) -> Result<(), BudgetGateError> {
        let epoch = {
            let state = self
                .persistence
                .state
                .lock()
                .map_err(|_| BudgetGateError::Unavailable)?;
            if state.failed || state.methods.contains_key(&method) {
                return Err(BudgetGateError::Unavailable);
            }
            state.epochs[method as usize]
        };
        let result = self
            .budget
            .reserve(method, self.policy.minimum_interval_ms(method))
            .await;
        let mut state = self
            .persistence
            .state
            .lock()
            .map_err(|_| BudgetGateError::Unavailable)?;
        if result.is_err() {
            state.failed = true;
        }
        // A concurrent observed 429 or DB failure can supersede this grant.
        if state.failed
            || state.methods.contains_key(&method)
            || state.epochs[method as usize] != epoch
        {
            return Err(BudgetGateError::Unavailable);
        }
        match result.map_err(|_| BudgetGateError::Unavailable)? {
            BudgetDecision::Granted => Ok(()),
            BudgetDecision::Deferred { retry_after } => Err(BudgetGateError::Deferred(retry_after)),
            BudgetDecision::Blocked => Err(BudgetGateError::Blocked),
        }
    }

    /// Drain before closing the DB pool. A failed/timeout write stays poisoned
    /// for this budget Arc; subsequent HTTP never resumes merely because DB heals.
    pub(crate) async fn settle_for(
        budget: &Arc<dyn SlackRequestBudget>,
    ) -> Result<(), BudgetGateError> {
        let persistence = budget_persistence(budget);
        loop {
            let (failed, pending) = {
                let state = persistence
                    .state
                    .lock()
                    .map_err(|_| BudgetGateError::Unavailable)?;
                (
                    state.failed,
                    state
                        .methods
                        .values()
                        .map(|method| (method.progress.subscribe(), method.requested))
                        .collect::<Vec<_>>(),
                )
            };
            if pending.is_empty() {
                return if failed {
                    Err(BudgetGateError::Unavailable)
                } else {
                    Ok(())
                };
            }
            for (progress, version) in pending {
                // Drain other already-observed responses even after one write
                // failed; never close their pool while they still need it.
                let _ = wait_persistence(progress, version).await;
            }
        }
    }

    pub(crate) async fn record_rate_limit(
        &self,
        method: SlackMethod,
        headers: &reqwest::header::HeaderMap,
    ) -> Result<Duration, BudgetGateError> {
        let mut values = headers.get_all(reqwest::header::RETRY_AFTER).iter();
        let first = values.next();
        let parsed = first
            .and_then(|value| value.to_str().ok())
            .and_then(|text| {
                if text.is_empty()
                    || text.len() > 10
                    || !text.bytes().all(|byte| byte.is_ascii_digit())
                {
                    return None;
                }
                text.parse::<u32>().ok()
            });
        let wait = if values.next().is_some() {
            None
        } else {
            parsed.map(|seconds| {
                Duration::from_secs(u64::from(seconds)).max(Duration::from_millis(
                    self.policy.minimum_interval_ms(method),
                ))
            })
        };
        let action = wait.map(RateAction::Defer).unwrap_or(RateAction::Block);
        let (progress, version, spawn) = {
            let mut state = self
                .persistence
                .state
                .lock()
                .map_err(|_| BudgetGateError::Unavailable)?;
            if state.failed {
                return Err(BudgetGateError::Unavailable);
            }
            let Some(epoch) = state.epochs[method as usize].checked_add(1) else {
                state.failed = true;
                return Err(BudgetGateError::Unavailable);
            };
            state.epochs[method as usize] = epoch;
            if let Some(pending) = state.methods.get_mut(&method) {
                let Some(version) = pending.requested.checked_add(1) else {
                    state.failed = true;
                    return Err(BudgetGateError::Unavailable);
                };
                let merged = pending.queued.map_or(action, |(_, old)| old.merge(action));
                pending.queued = Some((version, merged));
                pending.requested = version;
                (pending.progress.subscribe(), version, None)
            } else {
                let permit = match persistence_permits().try_acquire_owned() {
                    Ok(permit) => permit,
                    Err(_) => {
                        state.failed = true;
                        return Err(BudgetGateError::Unavailable);
                    }
                };
                let (sender, receiver) =
                    tokio::sync::watch::channel(PersistenceProgress::default());
                state.methods.insert(
                    method,
                    PendingMethod {
                        queued: Some((1, action)),
                        requested: 1,
                        progress: sender,
                    },
                );
                (receiver, 1, Some(permit))
            }
        };
        if let Some(permit) = spawn {
            // Max one coalescing writer per method/Arc budget, max 64 process-wide.
            // Cancelled callers do not cancel persistence; writes themselves have
            // a 5s bound. Failure/panic/shutdown poisons the shared HTTP gate.
            let guard = PersistenceTaskGuard {
                persistence: self.persistence.clone(),
                method,
                armed: true,
            };
            // Detach the handle deliberately; bounded shared progress/guard state
            // owns cancellation and shutdown accounting, not the HTTP waiter.
            drop(tokio::spawn(persist_rate_actions(
                self.budget.clone(),
                guard,
                permit,
            )));
        }
        wait_persistence(progress, version).await?;
        match wait {
            Some(wait) => Ok(wait),
            None => Err(BudgetGateError::Blocked),
        }
    }

    pub(crate) async fn observe_json_rate_limit(
        &self,
        method: SlackMethod,
        body: &[u8],
        headers: &reqwest::header::HeaderMap,
    ) -> Result<Option<Duration>, BudgetGateError> {
        let is_rate_limited = serde_json::from_slice::<Value>(body)
            .ok()
            .is_some_and(|value| {
                value.get("ok").and_then(Value::as_bool) == Some(false)
                    && value.get("error").and_then(Value::as_str) == Some("ratelimited")
            });
        if is_rate_limited {
            return self.record_rate_limit(method, headers).await.map(Some);
        }
        Ok(None)
    }
}

#[cfg(test)]
pub(crate) mod budget_tests {
    use super::*;
    use archive_core::slack_budget::{SlackBudgetError, SlackBudgetScope};
    use reqwest::header::{HeaderMap, HeaderValue, RETRY_AFTER};
    use std::{
        collections::BTreeMap,
        sync::{
            Mutex,
            atomic::{AtomicBool, Ordering},
        },
        time::Instant,
    };

    #[derive(Default)]
    struct MethodState {
        blocked: bool,
        deadline: Option<Instant>,
    }

    pub(crate) struct FakeBudget {
        scope: SlackBudgetScope,
        methods: Mutex<BTreeMap<SlackMethod, MethodState>>,
        fail: AtomicBool,
        granted: std::sync::atomic::AtomicUsize,
    }

    impl FakeBudget {
        pub(crate) fn new() -> Arc<Self> {
            Arc::new(Self {
                scope: SlackBudgetScope::new(uuid::Uuid::from_u128(1), "T123".into()).unwrap(),
                methods: Mutex::new(BTreeMap::new()),
                fail: AtomicBool::new(false),
                granted: Default::default(),
            })
        }

        pub(super) fn reservations(&self) -> usize {
            self.granted.load(Ordering::SeqCst)
        }

        fn available(&self) -> Result<(), SlackBudgetError> {
            if self.fail.load(Ordering::SeqCst) {
                Err(SlackBudgetError::Unavailable)
            } else {
                Ok(())
            }
        }
    }

    #[async_trait]
    impl SlackRequestBudget for FakeBudget {
        fn scope(&self) -> &SlackBudgetScope {
            &self.scope
        }

        async fn reserve(
            &self,
            method: SlackMethod,
            minimum_interval_ms: u64,
        ) -> Result<BudgetDecision, SlackBudgetError> {
            self.available()?;
            let mut methods = self.methods.lock().unwrap();
            let state = methods.entry(method).or_default();
            if state.blocked {
                return Ok(BudgetDecision::Blocked);
            }
            let now = Instant::now();
            if let Some(retry_after) = state
                .deadline
                .and_then(|deadline| deadline.checked_duration_since(now))
            {
                return Ok(BudgetDecision::Deferred { retry_after });
            }
            state.deadline = Some(now + Duration::from_millis(minimum_interval_ms));
            self.granted.fetch_add(1, Ordering::SeqCst);
            Ok(BudgetDecision::Granted)
        }

        async fn defer(
            &self,
            method: SlackMethod,
            retry_after: Duration,
        ) -> Result<(), SlackBudgetError> {
            self.available()?;
            let mut methods = self.methods.lock().unwrap();
            let state = methods.entry(method).or_default();
            let deadline = Instant::now() + retry_after;
            state.deadline = Some(state.deadline.map_or(deadline, |old| old.max(deadline)));
            Ok(())
        }

        async fn block(&self, method: SlackMethod) -> Result<(), SlackBudgetError> {
            self.available()?;
            self.methods
                .lock()
                .unwrap()
                .entry(method)
                .or_default()
                .blocked = true;
            Ok(())
        }
    }

    pub(crate) fn policy() -> SlackMethodPolicy {
        SlackMethodPolicy::new([1000; 8]).unwrap()
    }

    #[tokio::test]
    async fn shared_reservations_do_not_reserve_future_slots_or_claim_worker_fairness() {
        let budget = FakeBudget::new();
        let first = BudgetBinding::new(budget.clone(), policy());
        let second = BudgetBinding::new(budget.clone(), policy());
        assert_eq!(
            first.reserve(SlackMethod::ConversationsHistory).await,
            Ok(())
        );
        for _ in 0..10 {
            assert!(matches!(
                second.reserve(SlackMethod::ConversationsHistory).await,
                Err(BudgetGateError::Deferred(_))
            ));
        }
        // Different methods have different rows, not a global token key.
        assert_eq!(
            second.reserve(SlackMethod::ConversationsReplies).await,
            Ok(())
        );
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, HeaderValue::from_static("120"));
        assert_eq!(
            first
                .record_rate_limit(SlackMethod::UsersInfo, &headers)
                .await,
            Ok(Duration::from_secs(120))
        );
        assert!(matches!(
            second.reserve(SlackMethod::UsersInfo).await,
            Err(BudgetGateError::Deferred(_))
        ));
    }

    #[tokio::test]
    async fn ambiguous_missing_overflow_and_malformed_429_durably_block_before_return() {
        for values in [
            vec![],
            vec!["1", "2"],
            vec!["4294967296"],
            vec!["-1"],
            vec!["1.5"],
            vec![""],
            vec!["Wed, 21 Oct 2015 07:28:00 GMT"],
            vec!["1, 2"],
        ] {
            let budget = FakeBudget::new();
            let binding = BudgetBinding::new(budget.clone(), policy());
            let mut headers = HeaderMap::new();
            for value in values {
                headers.append(RETRY_AFTER, HeaderValue::from_str(value).unwrap());
            }
            assert_eq!(
                binding
                    .record_rate_limit(SlackMethod::AuthTest, &headers)
                    .await,
                Err(BudgetGateError::Blocked)
            );
            assert_eq!(
                budget.reserve(SlackMethod::AuthTest, 1000).await,
                Ok(BudgetDecision::Blocked)
            );
        }
        let budget = FakeBudget::new();
        budget.fail.store(true, Ordering::SeqCst);
        let binding = BudgetBinding::new(budget, policy());
        assert_eq!(
            binding
                .record_rate_limit(SlackMethod::AuthTest, &HeaderMap::new())
                .await,
            Err(BudgetGateError::Unavailable)
        );
        assert_eq!(
            binding.reserve(SlackMethod::AuthTest).await,
            Err(BudgetGateError::Unavailable)
        );
    }

    struct SlowBudget {
        inner: Arc<FakeBudget>,
        started: tokio::sync::Semaphore,
        release: tokio::sync::Semaphore,
        writes: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl SlackRequestBudget for SlowBudget {
        fn scope(&self) -> &SlackBudgetScope {
            self.inner.scope()
        }
        async fn reserve(
            &self,
            method: SlackMethod,
            spacing: u64,
        ) -> Result<BudgetDecision, SlackBudgetError> {
            self.inner.reserve(method, spacing).await
        }
        async fn defer(&self, method: SlackMethod, wait: Duration) -> Result<(), SlackBudgetError> {
            self.writes.fetch_add(1, Ordering::SeqCst);
            self.started.add_permits(1);
            self.release
                .acquire()
                .await
                .map_err(|_| SlackBudgetError::Unavailable)?
                .forget();
            self.inner.defer(method, wait).await
        }
        async fn block(&self, method: SlackMethod) -> Result<(), SlackBudgetError> {
            self.writes.fetch_add(1, Ordering::SeqCst);
            self.inner.block(method).await
        }
    }

    #[tokio::test]
    async fn cancelled_callers_keep_one_coalesced_writer_and_shutdown_drains_it() {
        let slow = Arc::new(SlowBudget {
            inner: FakeBudget::new(),
            started: tokio::sync::Semaphore::new(0),
            release: tokio::sync::Semaphore::new(0),
            writes: std::sync::atomic::AtomicUsize::new(0),
        });
        let budget: Arc<dyn SlackRequestBudget> = slow.clone();
        let first_binding = BudgetBinding::new(budget.clone(), policy());
        let second_binding = BudgetBinding::new(budget.clone(), policy());
        assert!(Arc::ptr_eq(
            &first_binding.persistence,
            &second_binding.persistence
        ));
        let first = tokio::spawn(async move {
            let mut headers = HeaderMap::new();
            headers.insert(RETRY_AFTER, HeaderValue::from_static("120"));
            first_binding
                .record_rate_limit(SlackMethod::AuthTest, &headers)
                .await
        });
        tokio::time::timeout(Duration::from_secs(1), slow.started.acquire())
            .await
            .unwrap()
            .unwrap()
            .forget();
        first.abort();
        assert!(first.await.unwrap_err().is_cancelled());
        assert_eq!(
            second_binding.reserve(SlackMethod::AuthTest).await,
            Err(BudgetGateError::Unavailable)
        );
        let record = second_binding.clone();
        let second = tokio::spawn(async move {
            record
                .record_rate_limit(SlackMethod::AuthTest, &HeaderMap::new())
                .await
        });
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if second_binding.persistence.state.lock().unwrap().methods[&SlackMethod::AuthTest]
                    .requested
                    >= 2
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            second_binding
                .persistence
                .state
                .lock()
                .unwrap()
                .methods
                .len(),
            1
        );
        assert_eq!(slow.writes.load(Ordering::SeqCst), 1);
        let drain_budget = budget.clone();
        let drain = tokio::spawn(async move { BudgetBinding::settle_for(&drain_budget).await });
        assert!(!drain.is_finished());
        slow.release.add_permits(1);
        assert_eq!(second.await.unwrap(), Err(BudgetGateError::Blocked));
        assert_eq!(drain.await.unwrap(), Ok(()));
        assert_eq!(slow.writes.load(Ordering::SeqCst), 2);
        assert_eq!(
            second_binding.reserve(SlackMethod::AuthTest).await,
            Err(BudgetGateError::Blocked)
        );
    }

    #[tokio::test]
    async fn failed_persistence_stays_fail_closed_even_if_the_database_recovers() {
        let budget = FakeBudget::new();
        let binding = BudgetBinding::new(budget.clone(), policy());
        budget.fail.store(true, Ordering::SeqCst);
        assert_eq!(
            binding
                .record_rate_limit(SlackMethod::AuthTest, &HeaderMap::new())
                .await,
            Err(BudgetGateError::Unavailable)
        );
        budget.fail.store(false, Ordering::SeqCst);
        assert_eq!(
            binding.reserve(SlackMethod::UsersInfo).await,
            Err(BudgetGateError::Unavailable)
        );
        let erased: Arc<dyn SlackRequestBudget> = budget;
        assert_eq!(
            BudgetBinding::settle_for(&erased).await,
            Err(BudgetGateError::Unavailable)
        );
        assert_eq!(
            BudgetBinding::new(erased, policy())
                .reserve(SlackMethod::AuthTest)
                .await,
            Err(BudgetGateError::Unavailable)
        );
    }

    struct DelayedGrantBudget {
        inner: Arc<FakeBudget>,
        started: tokio::sync::Semaphore,
        release: tokio::sync::Semaphore,
    }

    #[async_trait]
    impl SlackRequestBudget for DelayedGrantBudget {
        fn scope(&self) -> &SlackBudgetScope {
            self.inner.scope()
        }
        async fn reserve(
            &self,
            method: SlackMethod,
            spacing: u64,
        ) -> Result<BudgetDecision, SlackBudgetError> {
            let decision = self.inner.reserve(method, spacing).await?;
            self.started.add_permits(1);
            self.release
                .acquire()
                .await
                .map_err(|_| SlackBudgetError::Unavailable)?
                .forget();
            Ok(decision)
        }
        async fn defer(&self, method: SlackMethod, wait: Duration) -> Result<(), SlackBudgetError> {
            self.inner.defer(method, wait).await
        }
        async fn block(&self, method: SlackMethod) -> Result<(), SlackBudgetError> {
            self.inner.block(method).await
        }
    }

    #[tokio::test]
    async fn a_completed_429_supersedes_an_in_flight_old_grant() {
        let delayed = Arc::new(DelayedGrantBudget {
            inner: FakeBudget::new(),
            started: tokio::sync::Semaphore::new(0),
            release: tokio::sync::Semaphore::new(0),
        });
        let budget: Arc<dyn SlackRequestBudget> = delayed.clone();
        let old = BudgetBinding::new(budget.clone(), policy());
        let fresh = BudgetBinding::new(budget, policy());
        let grant = tokio::spawn(async move { old.reserve(SlackMethod::AuthTest).await });
        tokio::time::timeout(Duration::from_secs(1), delayed.started.acquire())
            .await
            .unwrap()
            .unwrap()
            .forget();
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, HeaderValue::from_static("120"));
        assert_eq!(
            fresh
                .record_rate_limit(SlackMethod::AuthTest, &headers)
                .await,
            Ok(Duration::from_secs(120))
        );
        assert!(fresh.persistence.state.lock().unwrap().methods.is_empty());
        delayed.release.add_permits(1);
        assert_eq!(grant.await.unwrap(), Err(BudgetGateError::Unavailable));
    }

    #[tokio::test]
    async fn json_rate_limit_is_shared_and_shorter_retry_cannot_shorten_the_deadline() {
        let budget = FakeBudget::new();
        let binding = BudgetBinding::new(budget.clone(), policy());
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, HeaderValue::from_static("7201"));
        let body = br#"{"ok":false,"error":"ratelimited"}"#;
        assert_eq!(
            binding
                .observe_json_rate_limit(SlackMethod::UsersList, body, &headers)
                .await,
            Ok(Some(Duration::from_secs(7201)))
        );
        headers.insert(RETRY_AFTER, HeaderValue::from_static("1"));
        binding
            .record_rate_limit(SlackMethod::UsersList, &headers)
            .await
            .unwrap();
        assert!(matches!(budget.reserve(SlackMethod::UsersList, 1000).await,
            Ok(BudgetDecision::Deferred { retry_after }) if retry_after > Duration::from_secs(7200)));
    }

    #[tokio::test]
    async fn all_official_api_transport_paths_refuse_http_when_shared_budget_defers() {
        use crate::membership::{
            MembershipHttpTransport, MembershipRequest, MembershipToken, ReqwestMembershipTransport,
        };
        use crate::public_discovery::{
            PublicDiscoveryRequest, PublicDiscoveryTransport, ReqwestPublicDiscoveryTransport,
        };
        use archive_core::directory::{DirectorySource, WorkspaceDirectoryScope};
        let budget = FakeBudget::new();
        budget
            .defer(SlackMethod::AuthTest, Duration::from_secs(120))
            .await
            .unwrap();
        budget
            .defer(SlackMethod::UsersInfo, Duration::from_secs(120))
            .await
            .unwrap();
        let token = SlackToken::from_secret("synthetic-token").unwrap();
        let mut source = SlackWebApiSource::new(
            token.clone(),
            SlackApiConfig::new("synthetic", "T123", "C123").unwrap(),
        )
        .unwrap()
        .with_budget(budget.clone(), policy())
        .unwrap();
        assert!(matches!(
            source.probe().await,
            Err(SourceError::RateLimited { .. })
        ));
        let membership = ReqwestMembershipTransport::new(
            MembershipToken::from_secret("synthetic-token").unwrap(),
        )
        .unwrap()
        .with_budget(budget.clone(), policy())
        .unwrap();
        assert!(matches!(
            membership
                .execute(MembershipRequest::UserInfo {
                    user_id: "U123".into()
                })
                .await,
            Err(archive_core::membership::MembershipSyncError::RateLimited { .. })
        ));
        let mut avatar = crate::avatar::AvatarSource::new("synthetic-token".into())
            .unwrap()
            .with_budget(budget.clone(), policy())
            .unwrap();
        assert!(matches!(
            avatar.verify_team("T123").await,
            Err(crate::avatar::SourceError::RateLimited { .. })
        ));
        assert!(matches!(
            avatar.fetch("U123").await,
            Err(crate::avatar::SourceError::BudgetDeferred { .. })
        ));
        let directory = crate::directory_transport::build_source_with_budget(
            "synthetic-token".into(),
            budget.clone(),
            policy(),
        )
        .unwrap();
        assert!(matches!(
            directory
                .acquire_workspace(&WorkspaceDirectoryScope {
                    workspace_id: uuid::Uuid::from_u128(1),
                    team_id: "T123".into()
                })
                .await,
            Err(archive_core::directory::DirectoryError::RateLimited { .. })
        ));
        let discovery =
            ReqwestPublicDiscoveryTransport::new(token, budget.clone(), policy()).unwrap();
        assert!(matches!(
            discovery.execute(PublicDiscoveryRequest::AuthTest).await,
            Err(crate::public_discovery::PublicDiscoveryError::RateLimited { .. })
        ));
        budget.fail.store(true, Ordering::SeqCst);
        assert_eq!(
            source.probe().await.unwrap_err(),
            SourceError::TransportFailure
        );
    }
}

#[async_trait]
impl SlackSource for SlackWebApiSource {
    async fn fetch_page(&mut self, request: SourceRequest) -> Result<SourcePage, SourceError> {
        if !self.preflighted {
            return Err(SourceError::PreflightRequired);
        }
        request
            .validate()
            .map_err(|_| SourceError::InvalidRequest)?;
        if request.team_id != self.config.expected_team_id {
            return Err(SourceError::WorkspaceMismatch);
        }
        if request.channel_id != self.config.allowed_channel_id {
            return Err(SourceError::ChannelNotAllowed);
        }

        let (endpoint, query) = match &request.kind {
            SourceRequestKind::History {
                oldest,
                latest,
                inclusive,
            } => {
                let mut query = vec![
                    ("channel", request.channel_id.clone()),
                    ("limit", request.limit.to_string()),
                ];
                append_cursor(&mut query, request.cursor.as_deref());
                append_window(&mut query, oldest.as_ref(), latest.as_ref(), *inclusive);
                ("conversations.history", query)
            }
            SourceRequestKind::Replies {
                thread_ts,
                oldest,
                latest,
                inclusive,
            } => {
                let mut query = vec![
                    ("channel", request.channel_id.clone()),
                    ("ts", thread_ts.as_str().to_owned()),
                    ("limit", request.limit.to_string()),
                ];
                append_cursor(&mut query, request.cursor.as_deref());
                append_window(&mut query, oldest.as_ref(), latest.as_ref(), *inclusive);
                ("conversations.replies", query)
            }
        };
        let response = self.request(Method::GET, endpoint, &query).await?;
        let value: Value = decode_json(&response.body)?;
        ensure_ok(&value, response.retry_after_seconds)?;
        let messages = value
            .get("messages")
            .and_then(Value::as_array)
            .ok_or(SourceError::InvalidResponse)?;
        if messages.len() > request.limit as usize {
            return Err(SourceError::InvalidResponse);
        }
        let has_more = value
            .get("has_more")
            .and_then(Value::as_bool)
            .ok_or(SourceError::InvalidResponse)?;
        let source_limited = match value.get("is_limited") {
            None => false,
            Some(value) => value.as_bool().ok_or(SourceError::InvalidResponse)?,
        };
        let next_cursor = match value.get("response_metadata") {
            None => None,
            Some(Value::Object(metadata)) => match metadata.get("next_cursor") {
                None => None,
                Some(Value::String(cursor)) if cursor.is_empty() => None,
                Some(Value::String(cursor)) => Some(cursor.clone()),
                Some(_) => return Err(SourceError::InvalidResponse),
            },
            Some(_) => return Err(SourceError::InvalidResponse),
        };
        if has_more != next_cursor.is_some() {
            return Err(SourceError::InvalidResponse);
        }
        if next_cursor.as_deref().is_some_and(|cursor| {
            cursor.len() > 4_096 || cursor.chars().any(|character| character.is_control())
        }) {
            return Err(SourceError::InvalidResponse);
        }
        Ok(SourcePage {
            payload: response.body,
            enumeration_complete: !has_more,
            source_limited,
            next_cursor,
        })
    }
}

fn append_cursor(query: &mut Vec<(&str, String)>, cursor: Option<&str>) {
    if let Some(cursor) = cursor {
        query.push(("cursor", cursor.to_owned()));
    }
}

fn append_window(
    query: &mut Vec<(&str, String)>,
    oldest: Option<&SlackTs>,
    latest: Option<&SlackTs>,
    inclusive: bool,
) {
    if let Some(oldest) = oldest {
        query.push(("oldest", oldest.as_str().to_owned()));
    }
    if let Some(latest) = latest {
        query.push(("latest", latest.as_str().to_owned()));
    }
    if oldest.is_some() || latest.is_some() {
        query.push(("inclusive", inclusive.to_string()));
    }
}

fn required_string<'a>(value: &'a Value, key: &str) -> Result<&'a str, SourceError> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or(SourceError::InvalidResponse)
}

fn decode_json<T: DeserializeOwned>(body: &[u8]) -> Result<T, SourceError> {
    serde_json::from_slice(body).map_err(|_| SourceError::InvalidResponse)
}

fn ensure_ok(value: &Value, retry_after_seconds: Option<u64>) -> Result<(), SourceError> {
    match value.get("ok").and_then(Value::as_bool) {
        Some(true) => Ok(()),
        Some(false) => Err(map_slack_error(
            value.get("error").and_then(Value::as_str),
            retry_after_seconds,
        )),
        None => Err(SourceError::InvalidResponse),
    }
}

/// A request that did not finish in time is told apart from other transport
/// failures; nothing of the underlying error (it can carry the URL) is kept.
fn transport_error(error: reqwest::Error) -> SourceError {
    if error.is_timeout() {
        SourceError::Timeout
    } else {
        SourceError::TransportFailure
    }
}

/// Slack `error` values the operator log tells apart (Slack Web API error
/// reference).  The log gets the table entry, never the response text, so a
/// value that is not listed stays an unspecified `ApiFailure`.
const LOGGED_API_ERRORS: &[&str] = &[
    "access_denied",
    "accesslimited",
    "account_inactive",
    "deprecated_endpoint",
    "ekm_access_denied",
    "fatal_error",
    "internal_error",
    "invalid_arg_name",
    "invalid_arguments",
    "invalid_array_arg",
    "invalid_charset",
    "invalid_form_data",
    "invalid_limit",
    "invalid_post_type",
    "invalid_ts_latest",
    "invalid_ts_oldest",
    "is_archived",
    "method_not_supported_for_channel_type",
    "missing_post_type",
    "no_such_subteam",
    "not_allowed_token_type",
    "org_login_required",
    "request_timeout",
    "restricted_action",
    "service_unavailable",
    "team_added_to_org",
    "two_factor_setup_required",
];

fn logged_api_error(error: &str) -> Option<&'static str> {
    LOGGED_API_ERRORS
        .iter()
        .copied()
        .find(|candidate| *candidate == error)
}

fn map_slack_error(error: Option<&str>, retry_after_seconds: Option<u64>) -> SourceError {
    match error {
        Some("invalid_auth") => SourceError::InvalidAuth,
        Some("missing_scope") => SourceError::MissingScope,
        Some("invalid_cursor") => SourceError::CursorExpired,
        Some("thread_not_found") => SourceError::ThreadNotFound,
        Some("channel_not_found")
        | Some("channel_is_limited_access")
        | Some("not_in_channel")
        | Some("no_permission") => SourceError::ChannelNotAllowed,
        Some("team_access_not_granted") => SourceError::WorkspaceMismatch,
        Some("not_authed") | Some("token_expired") | Some("token_revoked") => {
            SourceError::InvalidAuth
        }
        Some("ratelimited") => retry_after_seconds
            .map(|retry_after_seconds| SourceError::RateLimited {
                retry_after_seconds,
            })
            .unwrap_or(SourceError::ApiFailure),
        Some(error) => logged_api_error(error)
            .map(SourceError::ApiError)
            .unwrap_or(SourceError::ApiFailure),
        None => SourceError::ApiFailure,
    }
}

fn retry_after_seconds(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
}

fn rate_limit_error(headers: &reqwest::header::HeaderMap) -> SourceError {
    retry_after_seconds(headers)
        .map(|retry_after_seconds| SourceError::RateLimited {
            retry_after_seconds,
        })
        .unwrap_or(SourceError::ApiFailure)
}

fn required_bool(value: &serde_json::Map<String, Value>, key: &str) -> Result<bool, SourceError> {
    value
        .get(key)
        .and_then(Value::as_bool)
        .ok_or(SourceError::InvalidResponse)
}

pub(crate) fn workspace_slug_from_url(value: &str) -> Result<String, SourceError> {
    let url = Url::parse(value).map_err(|_| SourceError::InvalidResponse)?;
    if url.scheme() != "https"
        || url.username() != ""
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(SourceError::InvalidResponse);
    }
    let host = url.host_str().ok_or(SourceError::InvalidResponse)?;
    let slug = host
        .strip_suffix(".slack.com")
        .filter(|slug| !slug.is_empty())
        .ok_or(SourceError::InvalidResponse)?;
    if normalize_identifier(slug).is_err() {
        return Err(SourceError::InvalidResponse);
    }
    Ok(slug.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ImportMapping, ImportParser, ImportProvenance, ImportRunOptions, MockImportStore,
        MockSleeper, SourceError, SourceRequestKind, run_import_with_sleeper,
    };
    use archive_core::{SlackTs, SourceKind};
    use std::collections::HashMap;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        task::JoinHandle,
    };
    use uuid::Uuid;

    const TOKEN: &str = "test-token-value";
    const TEAM: &str = "T_EXPECTED";
    const CHANNEL: &str = APPROVED_CHANNEL_ID;
    const ROOT: &str = "1700000000.000001";

    #[derive(Clone)]
    struct MockResponse {
        status: u16,
        body: String,
        retry_after: Option<u64>,
        retry_after_raw: Vec<String>,
        location: Option<String>,
    }

    impl MockResponse {
        fn json(body: &str) -> Self {
            Self {
                status: 200,
                body: body.to_owned(),
                retry_after: None,
                retry_after_raw: Vec::new(),
                location: None,
            }
        }

        fn status(status: u16) -> Self {
            Self {
                status,
                body: String::new(),
                retry_after: None,
                retry_after_raw: Vec::new(),
                location: None,
            }
        }

        fn with_retry_after(mut self, seconds: u64) -> Self {
            self.retry_after = Some(seconds);
            self
        }

        fn with_location(mut self, location: impl Into<String>) -> Self {
            self.location = Some(location.into());
            self
        }
    }

    #[derive(Debug)]
    struct RecordedRequest {
        request_line: String,
        headers: HashMap<String, String>,
    }

    async fn mock_server(
        responses: Vec<MockResponse>,
    ) -> (String, JoinHandle<Vec<RecordedRequest>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let mut recorded = Vec::new();
            for response in responses {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut bytes = Vec::new();
                loop {
                    let mut chunk = [0_u8; 1024];
                    let count = stream.read(&mut chunk).await.unwrap();
                    if count == 0 {
                        break;
                    }
                    bytes.extend_from_slice(&chunk[..count]);
                    if bytes.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                    assert!(bytes.len() < 64 * 1024);
                }
                let text = String::from_utf8_lossy(&bytes);
                let mut lines = text.split("\r\n");
                let request_line = lines.next().unwrap_or_default().to_owned();
                let mut headers = HashMap::new();
                for line in lines {
                    if line.is_empty() {
                        break;
                    }
                    if let Some((key, value)) = line.split_once(':') {
                        headers.insert(key.to_ascii_lowercase(), value.trim().to_owned());
                    }
                }
                recorded.push(RecordedRequest {
                    request_line,
                    headers,
                });
                let reason = match response.status {
                    200 => "OK",
                    302 => "Found",
                    429 => "Too Many Requests",
                    500 => "Internal Server Error",
                    _ => "Synthetic",
                };
                let mut output = format!(
                    "HTTP/1.1 {} {}\r\nContent-Length: {}\r\nConnection: close\r\nContent-Type: application/json\r\n",
                    response.status,
                    reason,
                    response.body.len()
                );
                if let Some(seconds) = response.retry_after {
                    output.push_str(&format!("Retry-After: {seconds}\r\n"));
                }
                for value in response.retry_after_raw {
                    output.push_str(&format!("Retry-After: {value}\r\n"));
                }
                if let Some(location) = response.location {
                    output.push_str(&format!("Location: {location}\r\n"));
                }
                output.push_str("\r\n");
                output.push_str(&response.body);
                stream.write_all(output.as_bytes()).await.unwrap();
            }
            recorded
        });
        (format!("http://{address}/api/"), task)
    }

    fn config() -> SlackApiConfig {
        SlackApiConfig::approved(TEAM).unwrap()
    }

    fn make_source(base_url: &str) -> SlackWebApiSource {
        SlackWebApiSource::from_loopback_base_url(
            SlackToken::from_secret(TOKEN).unwrap(),
            config(),
            base_url,
        )
        .unwrap()
    }

    fn auth_ok(team_id: &str) -> MockResponse {
        MockResponse::json(&format!(
            "{{\"ok\":true,\"url\":\"https://{APPROVED_WORKSPACE_SLUG}.slack.com/\",\"team\":\"Synthetic\",\"team_id\":\"{team_id}\",\"user_id\":\"U_SYN\"}}"
        ))
    }

    fn info_ok(channel_id: &str) -> MockResponse {
        MockResponse::json(&format!(
            "{{\"ok\":true,\"context_team_id\":\"{TEAM}\",\"channel\":{{\"id\":\"{channel_id}\",\"name\":\"allowed\",\"is_private\":false,\"is_im\":false,\"is_mpim\":false,\"is_channel\":true,\"is_member\":true,\"is_archived\":false,\"is_shared\":false,\"is_ext_shared\":false,\"is_org_shared\":false,\"is_group\":false}}}}"
        ))
    }

    fn page(messages: &str, cursor: Option<&str>) -> MockResponse {
        page_with_flags(messages, cursor, cursor.is_some(), false)
    }

    fn page_with_flags(
        messages: &str,
        cursor: Option<&str>,
        has_more: bool,
        is_limited: bool,
    ) -> MockResponse {
        let next_cursor = cursor.unwrap_or("");
        MockResponse::json(&format!(
            "{{\"ok\":true,\"messages\":{messages},\"response_metadata\":{{\"next_cursor\":\"{next_cursor}\"}},\"has_more\":{has_more},\"is_limited\":{is_limited}}}"
        ))
    }

    fn mapping() -> ImportMapping {
        ImportMapping::single(
            Uuid::from_u128(0x1111),
            Uuid::from_u128(0x2222),
            TEAM,
            CHANNEL,
        )
        .unwrap()
    }

    fn provenance() -> ImportProvenance {
        ImportProvenance::new(
            "slack:conversations.history",
            "2026-09-22T00:00:00Z",
            SourceKind::History,
        )
        .unwrap()
    }

    fn history_kind() -> SourceRequestKind {
        SourceRequestKind::History {
            oldest: Some(SlackTs::parse("1700000000.000000").unwrap()),
            latest: Some(SlackTs::parse("1700000100.000000").unwrap()),
            inclusive: false,
        }
    }

    #[tokio::test]
    async fn preflight_is_required_and_target_is_rejected_before_http() {
        let (base_url, task) = mock_server(vec![auth_ok(TEAM), info_ok(CHANNEL)]).await;
        let mut source = make_source(&base_url);
        let request = SourceRequest {
            team_id: TEAM.to_owned(),
            channel_id: "C_OTHER".to_owned(),
            kind: history_kind(),
            cursor: None,
            limit: SLACK_DEFAULT_PAGE_LIMIT,
        };
        assert_eq!(
            source.fetch_page(request).await.unwrap_err(),
            SourceError::PreflightRequired
        );
        source.probe().await.unwrap();
        let request = SourceRequest {
            team_id: TEAM.to_owned(),
            channel_id: "C_OTHER".to_owned(),
            kind: history_kind(),
            cursor: None,
            limit: SLACK_DEFAULT_PAGE_LIMIT,
        };
        assert_eq!(
            source.fetch_page(request).await.unwrap_err(),
            SourceError::ChannelNotAllowed
        );
        let recorded = task.await.unwrap();
        assert_eq!(recorded.len(), 2);
    }

    #[tokio::test]
    async fn rate_limit_waits_and_pagination_reuses_cursor() {
        let messages_one = format!(
            "[{{\"type\":\"message\",\"team\":\"{TEAM}\",\"channel\":\"{CHANNEL}\",\"user\":\"U_SYN\",\"text\":\"one\",\"ts\":\"{ROOT}\"}}]"
        );
        let messages_two = format!(
            "[{{\"type\":\"message\",\"team\":\"{TEAM}\",\"channel\":\"{CHANNEL}\",\"user\":\"U_SYN\",\"text\":\"two\",\"ts\":\"1700000001.000001\"}}]"
        );
        let (base_url, task) = mock_server(vec![
            auth_ok(TEAM),
            info_ok(CHANNEL),
            MockResponse::status(429).with_retry_after(7),
            page(&messages_one, Some("cursor-1")),
            page(&messages_two, None),
        ])
        .await;
        let mut source = make_source(&base_url);
        source.probe().await.unwrap();
        let mut store = MockImportStore::default();
        let mut sleeper = MockSleeper::default();
        let report = run_import_with_sleeper(
            &mut source,
            &mut store,
            &ImportParser::default(),
            &mapping(),
            SourceKind::History,
            provenance(),
            "slack:history:C073XQXCZU6:window",
            ImportRunOptions {
                page_limit: SLACK_DEFAULT_PAGE_LIMIT,
                request_kind: history_kind(),
                ..ImportRunOptions::default()
            },
            &mut sleeper,
        )
        .await
        .unwrap();
        assert_eq!(report.pages_committed, 2);
        assert_eq!(sleeper.waits(), &[Duration::from_secs(7)]);
        assert_eq!(store.committed_pages().len(), 2);
        assert_eq!(store.committed_metadata().len(), 2);
        let recorded = task.await.unwrap();
        assert_eq!(recorded.len(), 5);
        assert!(recorded[2].request_line.contains("conversations.history"));
        assert!(!recorded[3].request_line.contains("cursor-1"));
        assert!(recorded[4].request_line.contains("cursor-1"));
    }

    #[tokio::test]
    async fn upstream_limited_empty_page_is_not_complete_coverage() {
        let (base_url, task) = mock_server(vec![
            auth_ok(TEAM),
            info_ok(CHANNEL),
            page_with_flags("[]", None, false, true),
        ])
        .await;
        let mut source = make_source(&base_url);
        source.probe().await.unwrap();
        let mut store = MockImportStore::default();
        let report = run_import_with_sleeper(
            &mut source,
            &mut store,
            &ImportParser::default(),
            &mapping(),
            SourceKind::History,
            provenance(),
            "slack:v1:limited-empty",
            ImportRunOptions {
                request_kind: history_kind(),
                ..ImportRunOptions::default()
            },
            &mut MockSleeper::default(),
        )
        .await
        .unwrap();
        assert!(report.enumeration_complete);
        assert!(report.source_limited);
        assert_eq!(report.pages_committed, 1);
        assert!(!store.checkpoint_is_complete());
        assert!(store.committed_states()[0].source_limited);
        assert_eq!(task.await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn has_more_and_cursor_type_mismatch_is_invalid_response() {
        let (base_url, task) = mock_server(vec![
            auth_ok(TEAM),
            info_ok(CHANNEL),
            page_with_flags("[]", Some("cursor-1"), false, false),
        ])
        .await;
        let mut source = make_source(&base_url);
        source.probe().await.unwrap();
        let error = source
            .fetch_page(SourceRequest {
                team_id: TEAM.to_owned(),
                channel_id: CHANNEL.to_owned(),
                kind: history_kind(),
                cursor: None,
                limit: SLACK_DEFAULT_PAGE_LIMIT,
            })
            .await
            .unwrap_err();
        assert_eq!(error, SourceError::InvalidResponse);
        assert_eq!(task.await.unwrap().len(), 3);
    }
    #[tokio::test]
    async fn json_rate_limit_preserves_large_retry_after_and_missing_header_stops() {
        let messages = format!(
            "[{{\"type\":\"message\",\"team\":\"{TEAM}\",\"channel\":\"{CHANNEL}\",\"user\":\"U_SYN\",\"text\":\"one\",\"ts\":\"{ROOT}\"}}]"
        );
        let (base_url, task) = mock_server(vec![
            auth_ok(TEAM),
            info_ok(CHANNEL),
            MockResponse::json("{\"ok\":false,\"error\":\"ratelimited\"}").with_retry_after(7_201),
            page(&messages, None),
        ])
        .await;
        let mut source = make_source(&base_url);
        source.probe().await.unwrap();
        let mut store = MockImportStore::default();
        let mut sleeper = MockSleeper::default();
        let report = run_import_with_sleeper(
            &mut source,
            &mut store,
            &ImportParser::default(),
            &mapping(),
            SourceKind::History,
            provenance(),
            "slack:history:large-retry-after",
            ImportRunOptions {
                request_kind: history_kind(),
                ..ImportRunOptions::default()
            },
            &mut sleeper,
        )
        .await
        .unwrap();
        assert_eq!(report.pages_committed, 1);
        assert_eq!(sleeper.waits(), &[Duration::from_secs(7_201)]);
        assert_eq!(task.await.unwrap().len(), 4);

        let (base_url, task) = mock_server(vec![
            auth_ok(TEAM),
            info_ok(CHANNEL),
            MockResponse::json("{\"ok\":false,\"error\":\"ratelimited\"}"),
        ])
        .await;
        let mut source = make_source(&base_url);
        source.probe().await.unwrap();
        let error = source
            .fetch_page(SourceRequest {
                team_id: TEAM.to_owned(),
                channel_id: CHANNEL.to_owned(),
                kind: history_kind(),
                cursor: None,
                limit: SLACK_DEFAULT_PAGE_LIMIT,
            })
            .await
            .unwrap_err();
        assert_eq!(error, SourceError::ApiFailure);
        assert_eq!(task.await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn conversation_flags_are_required_and_membership_is_enforced() {
        let (base_url, task) = mock_server(vec![
            auth_ok(TEAM),
            MockResponse::json(&format!(
                "{{\"ok\":true,\"context_team_id\":\"{TEAM}\",\"channel\":{{\"id\":\"{CHANNEL}\",\"name\":\"allowed\"}}}}"
            )),
        ])
        .await;
        let mut source = make_source(&base_url);
        assert_eq!(
            source.probe().await.unwrap_err(),
            SourceError::InvalidResponse
        );
        assert_eq!(task.await.unwrap().len(), 2);

        let (base_url, task) = mock_server(vec![
            auth_ok(TEAM),
            MockResponse::json(&format!(
                "{{\"ok\":true,\"context_team_id\":\"{TEAM}\",\"channel\":{{\"id\":\"{CHANNEL}\",\"name\":\"allowed\",\"is_private\":false,\"is_im\":false,\"is_mpim\":false,\"is_channel\":true,\"is_member\":false,\"is_archived\":false,\"is_shared\":false,\"is_ext_shared\":false,\"is_org_shared\":false,\"is_group\":false}}}}"
            )),
        ])
        .await;
        let mut source = make_source(&base_url);
        assert_eq!(
            source.probe().await.unwrap_err(),
            SourceError::ChannelNotAllowed
        );
        assert_eq!(task.await.unwrap().len(), 2);
    }

    fn make_source_with_config(base_url: &str, config: SlackApiConfig) -> SlackWebApiSource {
        SlackWebApiSource::from_loopback_base_url(
            SlackToken::from_secret(TOKEN).unwrap(),
            config,
            base_url,
        )
        .unwrap()
    }

    fn private_config() -> SlackApiConfig {
        config().with_private_channel_admission(PrivateChannelAdmission::Allowed)
    }

    /// Synthetic conversations.info body with every flag present. Later
    /// overrides win, so a public channel is the default shape.
    fn info_with_flags(overrides: &[(&str, bool)]) -> MockResponse {
        const DEFAULTS: [(&str, bool); 10] = [
            ("is_private", false),
            ("is_im", false),
            ("is_mpim", false),
            ("is_channel", true),
            ("is_group", false),
            ("is_member", true),
            ("is_archived", false),
            ("is_shared", false),
            ("is_ext_shared", false),
            ("is_org_shared", false),
        ];
        let fields = DEFAULTS
            .iter()
            .map(|(name, default)| {
                let value = overrides
                    .iter()
                    .rev()
                    .find(|(key, _)| key == name)
                    .map_or(*default, |(_, value)| *value);
                format!("\"{name}\":{value}")
            })
            .collect::<Vec<_>>()
            .join(",");
        MockResponse::json(&format!(
            "{{\"ok\":true,\"context_team_id\":\"{TEAM}\",\"channel\":{{\"id\":\"{CHANNEL}\",\"name\":\"allowed\",{fields}}}}}"
        ))
    }

    /// Slack reports a private group with `is_group` and `is_private`, never `is_channel`.
    fn private_group_overrides() -> Vec<(&'static str, bool)> {
        vec![
            ("is_private", true),
            ("is_group", true),
            ("is_channel", false),
        ]
    }

    #[tokio::test]
    async fn private_group_is_denied_by_default() {
        assert_eq!(config().private_channel, PrivateChannelAdmission::Denied);
        let (base_url, task) = mock_server(vec![
            auth_ok(TEAM),
            info_with_flags(&private_group_overrides()),
        ])
        .await;
        let mut source = make_source(&base_url);
        assert_eq!(
            source.probe().await.unwrap_err(),
            SourceError::ChannelNotAllowed
        );
        assert!(!source.is_preflighted());
        assert_eq!(task.await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn private_group_is_admitted_only_when_the_target_explicitly_allows_it() {
        let (base_url, task) = mock_server(vec![
            auth_ok(TEAM),
            info_with_flags(&private_group_overrides()),
        ])
        .await;
        let mut source = make_source_with_config(&base_url, private_config());
        let probe = source.probe().await.unwrap();
        assert!(probe.conversation.is_private);
        assert!(!probe.conversation.is_channel);
        assert!(probe.conversation.is_member);
        assert!(source.is_preflighted());
        assert_eq!(task.await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn private_group_admission_rejects_every_unsafe_or_contradictory_flag() {
        let extras: [(&str, bool); 10] = [
            ("is_member", false),
            ("is_archived", true),
            ("is_shared", true),
            ("is_ext_shared", true),
            ("is_org_shared", true),
            ("is_im", true),
            ("is_mpim", true),
            // A private flag without the group flag, and a group reported as a channel.
            ("is_group", false),
            ("is_channel", true),
            ("is_private", false),
        ];
        for (name, value) in extras {
            let mut overrides = private_group_overrides();
            overrides.push((name, value));
            let (base_url, task) =
                mock_server(vec![auth_ok(TEAM), info_with_flags(&overrides)]).await;
            let mut source = make_source_with_config(&base_url, private_config());
            assert_eq!(
                source.probe().await.unwrap_err(),
                SourceError::ChannelNotAllowed,
                "rejected shape: {name}={value}"
            );
            assert!(!source.is_preflighted());
            assert_eq!(task.await.unwrap().len(), 2);
        }
    }

    #[tokio::test]
    async fn private_group_admission_requires_every_flag_to_be_present() {
        let (base_url, task) = mock_server(vec![
            auth_ok(TEAM),
            MockResponse::json(&format!(
                "{{\"ok\":true,\"context_team_id\":\"{TEAM}\",\"channel\":{{\"id\":\"{CHANNEL}\",\"name\":\"allowed\",\"is_private\":true,\"is_im\":false,\"is_mpim\":false,\"is_channel\":false,\"is_member\":true,\"is_archived\":false,\"is_shared\":false,\"is_ext_shared\":false,\"is_org_shared\":false}}}}"
            )),
        ])
        .await;
        let mut source = make_source_with_config(&base_url, private_config());
        assert_eq!(
            source.probe().await.unwrap_err(),
            SourceError::InvalidResponse
        );
        assert_eq!(task.await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn public_channel_admission_is_unchanged_by_the_private_allowance() {
        let (base_url, task) = mock_server(vec![auth_ok(TEAM), info_with_flags(&[])]).await;
        let mut source = make_source_with_config(&base_url, private_config());
        let probe = source.probe().await.unwrap();
        assert!(!probe.conversation.is_private);
        assert!(probe.conversation.is_channel);
        assert_eq!(task.await.unwrap().len(), 2);

        // Public-looking shapes that carry a group marker or no channel marker stay
        // rejected. A channel with the private marker is a private shape (see the
        // private channel tests below), not a public one.
        for (name, value) in [("is_group", true), ("is_channel", false)] {
            let (base_url, task) =
                mock_server(vec![auth_ok(TEAM), info_with_flags(&[(name, value)])]).await;
            let mut source = make_source_with_config(&base_url, private_config());
            assert_eq!(
                source.probe().await.unwrap_err(),
                SourceError::ChannelNotAllowed,
                "rejected shape: {name}={value}"
            );
            assert_eq!(task.await.unwrap().len(), 2);
        }
    }

    /// Slack reports a private channel with `is_channel` and `is_private`, never `is_group`.
    fn private_channel_overrides() -> Vec<(&'static str, bool)> {
        vec![
            ("is_private", true),
            ("is_group", false),
            ("is_channel", true),
        ]
    }

    #[tokio::test]
    async fn private_channel_as_slack_reports_it_is_denied_by_default() {
        let (base_url, task) = mock_server(vec![
            auth_ok(TEAM),
            info_with_flags(&private_channel_overrides()),
        ])
        .await;
        let mut source = make_source(&base_url);
        assert_eq!(
            source.probe().await.unwrap_err(),
            SourceError::ChannelNotAllowed
        );
        assert!(!source.is_preflighted());
        assert_eq!(task.await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn private_channel_as_slack_reports_it_is_admitted_only_when_the_target_allows_it() {
        let (base_url, task) = mock_server(vec![
            auth_ok(TEAM),
            info_with_flags(&private_channel_overrides()),
        ])
        .await;
        let mut source = make_source_with_config(&base_url, private_config());
        let probe = source.probe().await.unwrap();
        assert!(probe.conversation.is_private);
        assert!(probe.conversation.is_channel);
        assert!(probe.conversation.is_member);
        assert!(source.is_preflighted());
        assert_eq!(task.await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn private_channel_admission_rejects_every_unsafe_flag() {
        let extras: [(&str, bool); 8] = [
            ("is_member", false),
            ("is_archived", true),
            ("is_shared", true),
            ("is_ext_shared", true),
            ("is_org_shared", true),
            ("is_im", true),
            ("is_mpim", true),
            // A group marker on top of the channel marker is a contradictory shape.
            ("is_group", true),
        ];
        for (name, value) in extras {
            let mut overrides = private_channel_overrides();
            overrides.push((name, value));
            let (base_url, task) =
                mock_server(vec![auth_ok(TEAM), info_with_flags(&overrides)]).await;
            let mut source = make_source_with_config(&base_url, private_config());
            assert_eq!(
                source.probe().await.unwrap_err(),
                SourceError::ChannelNotAllowed,
                "rejected shape: {name}={value}"
            );
            assert!(!source.is_preflighted());
            assert_eq!(task.await.unwrap().len(), 2);
        }
    }

    #[tokio::test]
    async fn live_preflight_rejects_archived_shared_and_unknown_flags_and_clears_old_probe() {
        for flag in [
            "is_archived",
            "is_shared",
            "is_ext_shared",
            "is_org_shared",
            "is_group",
        ] {
            let fixture = info_ok(CHANNEL);
            let mut value: Value = serde_json::from_str(&fixture.body).unwrap();
            value["channel"][flag] = true.into();
            let (base_url, task) =
                mock_server(vec![auth_ok(TEAM), MockResponse::json(&value.to_string())]).await;
            let mut source = make_source(&base_url);
            assert_eq!(
                source.probe().await.unwrap_err(),
                SourceError::ChannelNotAllowed
            );
            assert!(!source.is_preflighted());
            assert_eq!(task.await.unwrap().len(), 2);
        }
        let mut incomplete: Value = serde_json::from_str(&info_ok(CHANNEL).body).unwrap();
        incomplete["channel"]
            .as_object_mut()
            .unwrap()
            .remove("is_shared");
        let (base_url, task) = mock_server(vec![
            auth_ok(TEAM),
            info_ok(CHANNEL),
            auth_ok(TEAM),
            MockResponse::json(&incomplete.to_string()),
        ])
        .await;
        let mut source = make_source(&base_url);
        source.probe().await.unwrap();
        assert!(source.is_preflighted());
        assert_eq!(
            source.probe().await.unwrap_err(),
            SourceError::InvalidResponse
        );
        assert!(!source.is_preflighted());
        assert_eq!(task.await.unwrap().len(), 4);
    }

    #[tokio::test]
    async fn budgeted_http_and_json_rate_limits_are_shared_before_the_error_returns() {
        use super::budget_tests::{FakeBudget, policy};
        use crate::membership::{
            MembershipHttpTransport, MembershipRequest, MembershipToken, ReqwestMembershipTransport,
        };
        for status in [429, 200] {
            for values in [vec![], vec!["1", "2"], vec!["4294967296"], vec!["invalid"]] {
                let mut response = if status == 429 {
                    MockResponse::status(429)
                } else {
                    MockResponse::json("{\"ok\":false,\"error\":\"ratelimited\"}")
                };
                response.retry_after_raw = values.into_iter().map(ToOwned::to_owned).collect();
                let (base_url, task) = mock_server(vec![response]).await;
                let budget = FakeBudget::new();
                let mut source = SlackWebApiSource::from_loopback_base_url(
                    SlackToken::from_secret(TOKEN).unwrap(),
                    SlackApiConfig::new("synthetic", "T123", "C123").unwrap(),
                    &base_url,
                )
                .unwrap()
                .with_budget(budget.clone(), policy())
                .unwrap();
                assert_eq!(source.probe().await.unwrap_err(), SourceError::ApiFailure);
                assert_eq!(
                    budget.reserve(SlackMethod::AuthTest, 1000).await.unwrap(),
                    BudgetDecision::Blocked
                );
                let membership =
                    ReqwestMembershipTransport::new(MembershipToken::from_secret(TOKEN).unwrap())
                        .unwrap()
                        .with_budget(budget, policy())
                        .unwrap();
                assert!(matches!(
                    membership.execute(MembershipRequest::AuthTest).await,
                    Err(archive_core::membership::MembershipSyncError::Blocked)
                ));
                assert_eq!(task.await.unwrap().len(), 1);
            }
        }
        let (base_url, task) =
            mock_server(vec![MockResponse::status(429).with_retry_after(7201)]).await;
        let budget = FakeBudget::new();
        let mut source = SlackWebApiSource::from_loopback_base_url(
            SlackToken::from_secret(TOKEN).unwrap(),
            SlackApiConfig::new("synthetic", "T123", "C123").unwrap(),
            &base_url,
        )
        .unwrap()
        .with_budget(budget.clone(), policy())
        .unwrap();
        assert_eq!(
            source.probe().await.unwrap_err(),
            SourceError::RateLimited {
                retry_after_seconds: 7201
            }
        );
        assert!(
            matches!(budget.reserve(SlackMethod::AuthTest, 1000).await.unwrap(),
            BudgetDecision::Deferred { retry_after } if retry_after>Duration::from_secs(7200))
        );
        assert_eq!(task.await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn invalid_cursor_restarts_a_bounded_thread_without_advancing_before_commit() {
        let messages = format!(
            "[{{\"type\":\"message\",\"team\":\"{TEAM}\",\"channel\":\"{CHANNEL}\",\"user\":\"U_SYN\",\"text\":\"parent\",\"ts\":\"{ROOT}\"}},{{\"type\":\"message\",\"team\":\"{TEAM}\",\"channel\":\"{CHANNEL}\",\"user\":\"U_SYN\",\"text\":\"reply\",\"ts\":\"1700000000.000002\",\"thread_ts\":\"{ROOT}\"}}]"
        );
        let (base_url, task) = mock_server(vec![
            auth_ok(TEAM),
            info_ok(CHANNEL),
            MockResponse::json("{\"ok\":false,\"error\":\"invalid_cursor\"}"),
            page(&messages, None),
        ])
        .await;
        let mut source = make_source(&base_url);
        source.probe().await.unwrap();
        let mut store = MockImportStore::default();
        let report = run_import_with_sleeper(
            &mut source,
            &mut store,
            &ImportParser::default(),
            &mapping(),
            SourceKind::History,
            provenance(),
            "slack:replies:C073XQXCZU6:1700000000.000001",
            ImportRunOptions {
                initial_cursor: Some("expired-cursor".to_owned()),
                request_kind: SourceRequestKind::Replies {
                    thread_ts: SlackTs::parse(ROOT).unwrap(),
                    oldest: None,
                    latest: None,
                    inclusive: false,
                },
                max_cursor_recoveries: 1,
                ..ImportRunOptions::default()
            },
            &mut MockSleeper::default(),
        )
        .await
        .unwrap();
        assert_eq!(report.cursor_recoveries, 1);
        assert_eq!(store.committed_pages().len(), 1);
        assert_eq!(store.checkpoint(), None);
        let recorded = task.await.unwrap();
        assert_eq!(recorded.len(), 4);
        assert!(recorded[2].request_line.contains("expired-cursor"));
        assert!(!recorded[3].request_line.contains("expired-cursor"));
    }

    #[tokio::test]
    async fn classifies_auth_scope_and_http_failures_without_upstream_body() {
        let (base_url, task) = mock_server(vec![MockResponse::json(
            "{\"ok\":false,\"error\":\"invalid_auth\"}",
        )])
        .await;
        let mut source = make_source(&base_url);
        let error = source.probe().await.unwrap_err();
        assert_eq!(error, SourceError::InvalidAuth);
        assert_eq!(error.code(), "invalid_auth");
        assert!(!error.to_string().contains(TOKEN));
        let _ = task.await.unwrap();

        let (base_url, task) = mock_server(vec![
            auth_ok(TEAM),
            info_ok(CHANNEL),
            MockResponse::json("{\"ok\":false,\"error\":\"missing_scope\"}"),
        ])
        .await;
        let mut source = make_source(&base_url);
        source.probe().await.unwrap();
        let error = source
            .fetch_page(SourceRequest {
                team_id: TEAM.to_owned(),
                channel_id: CHANNEL.to_owned(),
                kind: history_kind(),
                cursor: None,
                limit: SLACK_DEFAULT_PAGE_LIMIT,
            })
            .await
            .unwrap_err();
        assert_eq!(error, SourceError::MissingScope);
        assert_eq!(error.code(), "missing_scope");
        let _ = task.await.unwrap();

        let (base_url, task) = mock_server(vec![
            auth_ok(TEAM),
            info_ok(CHANNEL),
            MockResponse::status(500),
        ])
        .await;
        let mut source = make_source(&base_url);
        source.probe().await.unwrap();
        let error = source
            .fetch_page(SourceRequest {
                team_id: TEAM.to_owned(),
                channel_id: CHANNEL.to_owned(),
                kind: history_kind(),
                cursor: None,
                limit: SLACK_DEFAULT_PAGE_LIMIT,
            })
            .await
            .unwrap_err();
        assert_eq!(error, SourceError::HttpFailure { status: 500 });
        assert_eq!(error.code(), "http_failure");
        let _ = task.await.unwrap();

        let (base_url, task) = mock_server(vec![
            auth_ok(TEAM),
            info_ok(CHANNEL),
            MockResponse::json("{\"ok\":false,\"error\":\"synthetic_api_failure\"}"),
        ])
        .await;
        let mut source = make_source(&base_url);
        source.probe().await.unwrap();
        let error = source
            .fetch_page(SourceRequest {
                team_id: TEAM.to_owned(),
                channel_id: CHANNEL.to_owned(),
                kind: history_kind(),
                cursor: None,
                limit: SLACK_DEFAULT_PAGE_LIMIT,
            })
            .await
            .unwrap_err();
        assert_eq!(error, SourceError::ApiFailure);
        assert_eq!(error.code(), "slack_api_error");
        assert!(!error.to_string().contains("synthetic_api_failure"));
        let _ = task.await.unwrap();
    }

    #[tokio::test]
    async fn revoked_token_fails_preflight_with_redacted_auth_error() {
        let (base_url, task) = mock_server(vec![MockResponse::json(
            "{\"ok\":false,\"error\":\"token_revoked\"}",
        )])
        .await;
        let mut source = make_source(&base_url);

        let error = source.probe().await.unwrap_err();

        assert_eq!(error, SourceError::InvalidAuth);
        assert_eq!(error.code(), "invalid_auth");
        assert!(!error.to_string().contains(TOKEN));
        assert_eq!(task.await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn workspace_mismatch_and_redirect_are_fail_closed_without_token_leak() {
        let (base_url, task) = mock_server(vec![auth_ok("T_OTHER")]).await;
        let mut source = make_source(&base_url);
        assert_eq!(
            source.probe().await.unwrap_err(),
            SourceError::WorkspaceMismatch
        );
        let _ = task.await.unwrap();

        let (base_url, task) =
            mock_server(vec![MockResponse::status(302).with_location(format!(
                "http://127.0.0.1:9/redirect?token={TOKEN}"
            ))])
            .await;
        let mut source = make_source(&base_url);
        let error = source.probe().await.unwrap_err();
        assert_eq!(error, SourceError::HttpFailure { status: 302 });
        assert!(!format!("{source:?}").contains(TOKEN));
        assert!(!error.to_string().contains(TOKEN));
        let recorded = task.await.unwrap();
        assert_eq!(recorded.len(), 1);
        assert!(!recorded[0].request_line.contains(TOKEN));
        let expected_authorization = format!("Bearer {TOKEN}");
        assert_eq!(
            recorded[0].headers.get("authorization"),
            Some(&expected_authorization)
        );
    }

    #[test]
    fn token_debug_and_config_debug_never_contain_secret() {
        let token = SlackToken::from_secret(TOKEN).unwrap();
        assert!(!format!("{token:?}").contains(TOKEN));
        let source = SlackWebApiSource::new(token, config()).unwrap();
        assert!(!format!("{source:?}").contains(TOKEN));
    }

    #[test]
    fn mock_endpoint_injection_requires_explicit_loopback_http() {
        let token = SlackToken::from_secret(TOKEN).unwrap();
        assert_eq!(
            SlackWebApiSource::from_loopback_base_url(
                token.clone(),
                config(),
                "https://127.0.0.1:12345/api/",
            )
            .unwrap_err(),
            SlackConfigError::InvalidEndpoint
        );
        assert_eq!(
            SlackWebApiSource::from_loopback_base_url(
                token.clone(),
                config(),
                "http://example.invalid:12345/api/",
            )
            .unwrap_err(),
            SlackConfigError::InvalidEndpoint
        );
        assert_eq!(
            SlackWebApiSource::from_loopback_base_url(
                token.clone(),
                config(),
                "http://127.0.0.1/api/",
            )
            .unwrap_err(),
            SlackConfigError::InvalidEndpoint
        );
        assert!(
            SlackWebApiSource::from_loopback_base_url(
                token,
                config(),
                "http://127.0.0.1:12345/api/",
            )
            .is_ok()
        );
    }

    #[test]
    fn logged_slack_errors_keep_only_a_table_entry() {
        for error in ["internal_error", "service_unavailable", "request_timeout"] {
            let mapped = map_slack_error(Some(error), None);
            assert_eq!(mapped, SourceError::ApiError(error));
            assert_eq!(mapped.code(), "slack_api_error");
            assert_eq!(mapped.detail().as_deref(), Some(error));
            assert_eq!(mapped.to_string(), SourceError::ApiFailure.to_string());
        }
        // Not in the table: the value is dropped, not carried.
        let unknown = map_slack_error(Some("synthetic_api_failure"), None);
        assert_eq!(unknown, SourceError::ApiFailure);
        assert_eq!(unknown.detail(), None);
        assert_eq!(map_slack_error(None, None), SourceError::ApiFailure);
        // The mappings that already existed are unchanged.
        assert_eq!(
            map_slack_error(Some("invalid_auth"), None),
            SourceError::InvalidAuth
        );
        assert_eq!(
            map_slack_error(Some("ratelimited"), None),
            SourceError::ApiFailure
        );
        assert_eq!(
            map_slack_error(Some("ratelimited"), Some(3)),
            SourceError::RateLimited {
                retry_after_seconds: 3
            }
        );
        assert_eq!(
            SourceError::HttpFailure { status: 503 }.detail().as_deref(),
            Some("503")
        );
        assert_eq!(SourceError::TransportFailure.detail(), None);
        let mut sorted = LOGGED_API_ERRORS.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), LOGGED_API_ERRORS.len());
        assert!(LOGGED_API_ERRORS.iter().all(|entry| {
            !entry.is_empty() && entry.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
        }));
    }

    /// One source per turn, as the public collector makes them.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn sources_that_share_a_client_reuse_one_connection() {
        use crate::slack_http::test_net;
        use std::sync::atomic::Ordering;
        for (shared, connections) in [(true, 1), (false, 3)] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base_url = format!("http://{}/api/", listener.local_addr().unwrap());
            let seen = test_net::serve(listener, |_, request| {
                Some(if request.contains("auth.test") {
                    auth_ok(TEAM).body
                } else {
                    info_ok(CHANNEL).body
                })
            });
            let http = SlackHttpClient::new().unwrap();
            for _ in 0..3 {
                let own = SlackHttpClient::new().unwrap();
                let mut source = SlackWebApiSource::with_base_url(
                    SlackToken::from_secret(TOKEN).unwrap(),
                    config(),
                    Url::parse(&base_url).unwrap(),
                    if shared { &http } else { &own },
                )
                .unwrap();
                source.probe().await.unwrap();
            }
            assert_eq!(seen.requests.load(Ordering::SeqCst), 6);
            assert_eq!(seen.connections.load(Ordering::SeqCst), connections);
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_replaced_connection_spends_one_budget_reservation() {
        use super::budget_tests::{FakeBudget, policy};
        use crate::slack_http::test_net;
        use std::sync::atomic::Ordering;
        let (listener, held) = test_net::unanswering("127.0.0.1:0");
        let base_url = format!("http://{}/api/", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            test_net::serve(listener, |_, _| {
                Some("{\"ok\":false,\"error\":\"invalid_auth\"}".to_owned())
            })
        });
        let budget = FakeBudget::new();
        let mut source = SlackWebApiSource::with_base_url(
            SlackToken::from_secret(TOKEN).unwrap(),
            SlackApiConfig::new("synthetic", "T123", "C123").unwrap(),
            Url::parse(&base_url).unwrap(),
            &SlackHttpClient::with_connect_timeout(Duration::from_millis(400)).unwrap(),
        )
        .unwrap()
        .with_budget(budget.clone(), policy())
        .unwrap();
        assert_eq!(source.probe().await.unwrap_err(), SourceError::InvalidAuth);
        assert_eq!(server.await.unwrap().requests.load(Ordering::SeqCst), 1);
        assert_eq!(budget.reservations(), 1);
        drop(held);
    }

    #[tokio::test]
    async fn a_request_that_does_not_finish_is_a_timeout_not_a_transport_failure() {
        let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = silent.local_addr().unwrap();
        let _held = tokio::spawn(async move {
            // Accept and never answer.
            let connection = silent.accept().await;
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            drop(connection);
        });
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_millis(100))
            .build()
            .unwrap();
        let error = client
            .get(format!("http://{address}/"))
            .send()
            .await
            .unwrap_err();
        assert_eq!(transport_error(error), SourceError::Timeout);
        assert_eq!(SourceError::Timeout.code(), "timeout");

        // A refused connection stays a plain transport failure.
        let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_address = closed.local_addr().unwrap();
        drop(closed);
        let error = client
            .get(format!("http://{closed_address}/"))
            .send()
            .await
            .unwrap_err();
        assert_eq!(transport_error(error), SourceError::TransportFailure);
    }
}
