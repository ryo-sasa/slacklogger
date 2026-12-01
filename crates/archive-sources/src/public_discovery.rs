//! Bounded, metadata-only discovery. Success means complete traversal, NOT an
//! atomic Slack snapshot or permission to expand a frozen collection/import plan.
//! No joining, message requests, channel names, topics, or purposes are exported.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    sync::Arc,
    time::Duration,
};

use archive_core::slack_budget::{
    SlackBudgetScope, SlackMethod, SlackMethodPolicy, SlackRequestBudget,
};
use archive_core::{membership::valid_slack_id, normalize_identifier};
use async_trait::async_trait;
use reqwest::{Client, Method, StatusCode, redirect::Policy};
use serde_json::Value;
use tokio::time::Instant;
use uuid::Uuid;

use crate::slack_api::{BudgetBinding, BudgetGateError, SlackToken, workspace_slug_from_url};

pub const PUBLIC_DISCOVERY_PAGE_SIZE: usize = 200;
pub const PUBLIC_DISCOVERY_MAX_RESPONSE_BYTES: usize = 1024 * 1024;
pub const PUBLIC_DISCOVERY_MAX_INPUT_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Eq, PartialEq)]
pub struct PublicDiscoveryScope {
    workspace_id: Uuid,
    workspace_slug: String,
    team_id: String,
}

impl PublicDiscoveryScope {
    pub fn new(
        workspace_id: Uuid,
        workspace_slug: String,
        team_id: String,
    ) -> Result<Self, PublicDiscoveryError> {
        if workspace_id.is_nil()
            || !valid_slack_id(&team_id, b"T")
            || normalize_identifier(&workspace_slug).ok().as_deref()
                != Some(workspace_slug.as_str())
            || workspace_slug.is_empty()
            || workspace_slug.len() > 128
        {
            return Err(PublicDiscoveryError::Configuration);
        }
        Ok(Self {
            workspace_id,
            workspace_slug,
            team_id,
        })
    }

    pub fn workspace_id(&self) -> Uuid {
        self.workspace_id
    }
    pub fn workspace_slug(&self) -> &str {
        &self.workspace_slug
    }
    pub fn team_id(&self) -> &str {
        &self.team_id
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PublicDiscoveryError {
    Configuration,
    ScopeRejected,
    Incomplete,
    Capacity,
    Unavailable,
    Blocked,
    RateLimited { retry_after: Duration },
}

impl fmt::Display for PublicDiscoveryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Configuration => "public_discovery_configuration_invalid",
            Self::ScopeRejected => "public_discovery_scope_rejected",
            Self::Incomplete => "public_discovery_incomplete",
            Self::Capacity => "public_discovery_capacity_exceeded",
            Self::Unavailable => "public_discovery_unavailable",
            Self::Blocked => "public_discovery_blocked",
            Self::RateLimited { .. } => "public_discovery_rate_limited",
        })
    }
}

impl std::error::Error for PublicDiscoveryError {}

/// One primary reason per excluded ID, with explicit deterministic precedence.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum PublicChannelExclusion {
    OtherTeam,
    DirectMessage,
    MultiPartyDirectMessage,
    Private,
    NotPublicChannel,
    Archived,
    ExternalShared,
    OrganizationShared,
    Shared,
    BotNotMember,
    /// Private channel whose channel and group markers are both set or both unset.
    PrivateShapeMismatch,
    /// Private channel with a legacy G-prefixed ID, which the DB refuses.
    PrivateLegacyId,
}

/// Whether discovery also asks Slack for private channels. Off is the default:
/// the request then carries exactly `types=public_channel`, as before. When on,
/// a private channel is eligible only if the bot is a member, and every other
/// flag must be the safe shape. Public rules never change.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PrivateDiscovery {
    #[default]
    Off,
    BotMemberPrivateChannels,
}

/// Outcome of one conversations.list entry. Excluded channels keep their reason.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Classified {
    Public,
    PrivateMember,
    Excluded(PublicChannelExclusion),
}

impl PublicChannelExclusion {
    pub const fn code(self) -> &'static str {
        match self {
            Self::OtherTeam => "other_team",
            Self::DirectMessage => "direct_message",
            Self::MultiPartyDirectMessage => "multi_party_direct_message",
            Self::Private => "private",
            Self::NotPublicChannel => "not_public_channel",
            Self::Archived => "archived",
            Self::ExternalShared => "external_shared",
            Self::OrganizationShared => "organization_shared",
            Self::Shared => "shared",
            Self::BotNotMember => "bot_not_member",
            Self::PrivateShapeMismatch => "private_shape_mismatch",
            Self::PrivateLegacyId => "private_legacy_id",
        }
    }
}

/// Private fields/no Deserialize: only the completed acquisition creates this.
/// IDs are the only channel metadata; provider bodies are not stored here.
pub struct CompletePublicDiscovery {
    scope: PublicDiscoveryScope,
    eligible_channel_ids: BTreeSet<String>,
    eligible_private_channel_ids: BTreeSet<String>,
    excluded: BTreeMap<PublicChannelExclusion, BTreeSet<String>>,
    pages: u32,
}

impl CompletePublicDiscovery {
    pub fn scope(&self) -> &PublicDiscoveryScope {
        &self.scope
    }
    pub fn eligible_channel_ids(&self) -> &BTreeSet<String> {
        &self.eligible_channel_ids
    }
    /// Empty unless discovery ran with `PrivateDiscovery::BotMemberPrivateChannels`.
    pub fn eligible_private_channel_ids(&self) -> &BTreeSet<String> {
        &self.eligible_private_channel_ids
    }
    pub fn excluded_channel_ids(&self) -> &BTreeMap<PublicChannelExclusion, BTreeSet<String>> {
        &self.excluded
    }
    pub fn excluded_reason_counts(&self) -> BTreeMap<PublicChannelExclusion, usize> {
        self.excluded
            .iter()
            .map(|(reason, ids)| (*reason, ids.len()))
            .collect()
    }
    pub fn pages(&self) -> u32 {
        self.pages
    }
}

impl fmt::Debug for CompletePublicDiscovery {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CompletePublicDiscovery")
            .field("eligible_count", &self.eligible_channel_ids.len())
            .field(
                "eligible_private_count",
                &self.eligible_private_channel_ids.len(),
            )
            .field("excluded_reason_counts", &self.excluded_reason_counts())
            .field("pages", &self.pages)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug)]
pub struct PublicDiscoveryLimits {
    pub max_pages: u32,
    pub max_channels: usize,
    pub max_input_bytes: usize,
    pub timeout: Duration,
}

impl Default for PublicDiscoveryLimits {
    fn default() -> Self {
        Self {
            max_pages: 100,
            max_channels: 10_000,
            max_input_bytes: PUBLIC_DISCOVERY_MAX_INPUT_BYTES,
            timeout: Duration::from_secs(300),
        }
    }
}

impl PublicDiscoveryLimits {
    fn validate(&self) -> Result<(), PublicDiscoveryError> {
        if !(1..=1000).contains(&self.max_pages)
            || !(1..=10_000).contains(&self.max_channels)
            || !(1..=PUBLIC_DISCOVERY_MAX_INPUT_BYTES).contains(&self.max_input_bytes)
            || self.timeout.is_zero()
            || self.timeout > Duration::from_secs(300)
        {
            return Err(PublicDiscoveryError::Configuration);
        }
        Ok(())
    }
}

/// Closed methods only. Debug deliberately omits cursor.
#[derive(Clone, Eq, PartialEq)]
pub enum PublicDiscoveryRequest {
    AuthTest,
    /// `private` adds `private_channel` to `types`. It is set only when the
    /// discovery was constructed with `BotMemberPrivateChannels`.
    ConversationsList {
        cursor: Option<String>,
        private: bool,
    },
}

impl PublicDiscoveryRequest {
    pub fn method(&self) -> SlackMethod {
        match self {
            Self::AuthTest => SlackMethod::AuthTest,
            Self::ConversationsList { .. } => SlackMethod::ConversationsList,
        }
    }
}

impl fmt::Debug for PublicDiscoveryRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PublicDiscoveryRequest")
            .field("method", &self.method())
            .finish_non_exhaustive()
    }
}

/// Success bodies exist only for parsing; errors contain fixed codes/no raw data.
pub struct PublicDiscoveryHttpResponse {
    status: u16,
    retry_after: Option<Duration>,
    body: Vec<u8>,
}

impl PublicDiscoveryHttpResponse {
    pub fn new(
        status: u16,
        retry_after: Option<Duration>,
        body: Vec<u8>,
    ) -> Result<Self, PublicDiscoveryError> {
        if !(100..=599).contains(&status) || body.len() > PUBLIC_DISCOVERY_MAX_RESPONSE_BYTES {
            return Err(PublicDiscoveryError::Capacity);
        }
        Ok(Self {
            status,
            retry_after,
            body,
        })
    }
}

#[async_trait]
pub trait PublicDiscoveryTransport: Send + Sync {
    fn budget_scope(&self) -> Option<&SlackBudgetScope> {
        None
    }
    async fn execute(
        &self,
        request: PublicDiscoveryRequest,
    ) -> Result<PublicDiscoveryHttpResponse, PublicDiscoveryError>;
}

/// Fixed official HTTPS transport. A durable budget is mandatory, not optional.
pub struct ReqwestPublicDiscoveryTransport {
    client: Client,
    token: SlackToken,
    budget: BudgetBinding,
}

impl ReqwestPublicDiscoveryTransport {
    pub fn new(
        token: SlackToken,
        budget: Arc<dyn SlackRequestBudget>,
        policy: SlackMethodPolicy,
    ) -> Result<Self, PublicDiscoveryError> {
        let client = Client::builder()
            .https_only(true)
            .no_proxy()
            .redirect(Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|_| PublicDiscoveryError::Configuration)?;
        Ok(Self {
            client,
            token,
            budget: BudgetBinding::new(budget, policy),
        })
    }
}

/// The exact `types` value. Only the explicit private mode adds `private_channel`.
pub(crate) fn conversation_types(private: bool) -> &'static str {
    if private {
        "public_channel,private_channel"
    } else {
        "public_channel"
    }
}

fn budget_error(error: BudgetGateError) -> PublicDiscoveryError {
    match error {
        BudgetGateError::Deferred(retry_after) => PublicDiscoveryError::RateLimited { retry_after },
        BudgetGateError::Blocked => PublicDiscoveryError::Blocked,
        BudgetGateError::Unavailable => PublicDiscoveryError::Unavailable,
    }
}

#[async_trait]
impl PublicDiscoveryTransport for ReqwestPublicDiscoveryTransport {
    fn budget_scope(&self) -> Option<&SlackBudgetScope> {
        Some(self.budget.scope())
    }

    async fn execute(
        &self,
        request: PublicDiscoveryRequest,
    ) -> Result<PublicDiscoveryHttpResponse, PublicDiscoveryError> {
        let method = request.method();
        let mut query = Vec::new();
        if let PublicDiscoveryRequest::ConversationsList { cursor, private } = &request {
            // Request all public channels, including archived/nonmembers, so
            // exclusion counts cover the completed traversal. Never join. Private
            // channels are requested only in the explicit private mode.
            query.push(("types", conversation_types(*private).to_owned()));
            query.push(("exclude_archived", "false".to_owned()));
            query.push(("limit", PUBLIC_DISCOVERY_PAGE_SIZE.to_string()));
            if let Some(cursor) = cursor {
                if !valid_cursor(cursor) {
                    return Err(PublicDiscoveryError::Configuration);
                }
                query.push(("cursor", cursor.clone()));
            }
        }
        self.budget.reserve(method).await.map_err(budget_error)?;
        let verb = if method == SlackMethod::AuthTest {
            Method::POST
        } else {
            Method::GET
        };
        let mut response = self
            .client
            .request(verb, format!("https://slack.com/api/{}", method.as_str()))
            .bearer_auth(self.token.as_str())
            .query(&query)
            .send()
            .await
            .map_err(|_| PublicDiscoveryError::Unavailable)?;
        let status = response.status();
        if status == StatusCode::TOO_MANY_REQUESTS {
            let retry_after = self
                .budget
                .record_rate_limit(method, response.headers())
                .await
                .map_err(budget_error)?;
            return Err(PublicDiscoveryError::RateLimited { retry_after });
        }
        if !status.is_success() {
            return Err(if matches!(status.as_u16(), 401 | 403) {
                PublicDiscoveryError::Blocked
            } else {
                PublicDiscoveryError::Unavailable
            });
        }
        response
            .headers()
            .iter()
            .try_fold(0usize, |size, (key, value)| {
                size.checked_add(key.as_str().len())
                    .and_then(|size| size.checked_add(value.as_bytes().len()))
                    .filter(|size| *size <= 16 * 1024)
                    .ok_or(PublicDiscoveryError::Capacity)
            })?;
        if response
            .content_length()
            .is_some_and(|size| size > PUBLIC_DISCOVERY_MAX_RESPONSE_BYTES as u64)
        {
            return Err(PublicDiscoveryError::Capacity);
        }
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| PublicDiscoveryError::Unavailable)?
        {
            if chunk.len() > PUBLIC_DISCOVERY_MAX_RESPONSE_BYTES.saturating_sub(body.len()) {
                return Err(PublicDiscoveryError::Capacity);
            }
            body.extend_from_slice(&chunk);
        }
        if let Some(retry_after) = self
            .budget
            .observe_json_rate_limit(method, &body, response.headers())
            .await
            .map_err(budget_error)?
        {
            return Err(PublicDiscoveryError::RateLimited { retry_after });
        }
        PublicDiscoveryHttpResponse::new(status.as_u16(), None, body)
    }
}

pub struct PublicChannelDiscovery {
    scope: PublicDiscoveryScope,
    limits: PublicDiscoveryLimits,
    transport: Arc<dyn PublicDiscoveryTransport>,
    private: PrivateDiscovery,
}

impl PublicChannelDiscovery {
    pub fn new(
        scope: PublicDiscoveryScope,
        limits: PublicDiscoveryLimits,
        transport: Arc<dyn PublicDiscoveryTransport>,
    ) -> Result<Self, PublicDiscoveryError> {
        limits.validate()?;
        if let Some(binding) = transport.budget_scope()
            && (binding.workspace_id() != scope.workspace_id || binding.team_id() != scope.team_id)
        {
            return Err(PublicDiscoveryError::ScopeRejected);
        }
        Ok(Self {
            scope,
            limits,
            transport,
            private: PrivateDiscovery::Off,
        })
    }

    /// Explicit opt-in for bot-member private channels. Default is `Off`.
    pub fn with_private_discovery(mut self, private: PrivateDiscovery) -> Self {
        self.private = private;
        self
    }

    async fn request(
        &self,
        request: PublicDiscoveryRequest,
        input_bytes: &mut usize,
    ) -> Result<Value, PublicDiscoveryError> {
        let response = self.transport.execute(request).await?;
        match response.status {
            429 => {
                return Err(response
                    .retry_after
                    .map(|retry_after| PublicDiscoveryError::RateLimited { retry_after })
                    .unwrap_or(PublicDiscoveryError::Blocked));
            }
            401 | 403 => return Err(PublicDiscoveryError::Blocked),
            200..=299 => {}
            _ => return Err(PublicDiscoveryError::Unavailable),
        }
        *input_bytes = input_bytes
            .checked_add(response.body.len())
            .ok_or(PublicDiscoveryError::Capacity)?;
        if *input_bytes > self.limits.max_input_bytes {
            return Err(PublicDiscoveryError::Capacity);
        }
        let value: Value =
            serde_json::from_slice(&response.body).map_err(|_| PublicDiscoveryError::Incomplete)?;
        match value.get("ok").and_then(Value::as_bool) {
            Some(true) => {}
            Some(false) => {
                return Err(match value.get("error").and_then(Value::as_str) {
                    Some("ratelimited") => response
                        .retry_after
                        .map(|retry_after| PublicDiscoveryError::RateLimited { retry_after })
                        .unwrap_or(PublicDiscoveryError::Blocked),
                    Some(
                        "invalid_auth"
                        | "not_authed"
                        | "token_revoked"
                        | "token_expired"
                        | "missing_scope"
                        | "not_allowed_token_type"
                        | "team_access_not_granted",
                    ) => PublicDiscoveryError::Blocked,
                    _ => PublicDiscoveryError::Incomplete,
                });
            }
            None => return Err(PublicDiscoveryError::Incomplete),
        }
        reject_partial(&value)?;
        Ok(value)
    }

    pub async fn discover(&self) -> Result<CompletePublicDiscovery, PublicDiscoveryError> {
        let deadline = Instant::now() + self.limits.timeout;
        let result = tokio::time::timeout_at(deadline, self.acquire())
            .await
            .map_err(|_| PublicDiscoveryError::Unavailable)?;
        if Instant::now() >= deadline {
            return Err(PublicDiscoveryError::Unavailable);
        }
        result
    }

    async fn acquire(&self) -> Result<CompletePublicDiscovery, PublicDiscoveryError> {
        let mut input_bytes = 0;
        let auth = self
            .request(PublicDiscoveryRequest::AuthTest, &mut input_bytes)
            .await?;
        if string(&auth, "team_id")? != self.scope.team_id
            || workspace_slug_from_url(string(&auth, "url")?)
                .ok()
                .as_deref()
                != Some(self.scope.workspace_slug.as_str())
            || !valid_slack_id(string(&auth, "bot_id")?, b"B")
            || !valid_slack_id(string(&auth, "user_id")?, b"UW")
        {
            return Err(PublicDiscoveryError::ScopeRejected);
        }
        let mut result = CompletePublicDiscovery {
            scope: self.scope.clone(),
            eligible_channel_ids: BTreeSet::new(),
            eligible_private_channel_ids: BTreeSet::new(),
            excluded: BTreeMap::new(),
            pages: 0,
        };
        let mut seen_ids = BTreeSet::new();
        let mut seen_cursors = BTreeSet::new();
        let mut cursor = None;
        loop {
            if result.pages >= self.limits.max_pages {
                return Err(PublicDiscoveryError::Incomplete);
            }
            let page = self
                .request(
                    PublicDiscoveryRequest::ConversationsList {
                        cursor: cursor.clone(),
                        private: self.private == PrivateDiscovery::BotMemberPrivateChannels,
                    },
                    &mut input_bytes,
                )
                .await?;
            result.pages += 1;
            if let Some(context) = page.get("context_team_id")
                && context.as_str() != Some(self.scope.team_id.as_str())
            {
                return Err(PublicDiscoveryError::ScopeRejected);
            }
            let channels = page
                .get("channels")
                .and_then(Value::as_array)
                .ok_or(PublicDiscoveryError::Incomplete)?;
            if channels.len() > PUBLIC_DISCOVERY_PAGE_SIZE {
                return Err(PublicDiscoveryError::Incomplete);
            }
            for channel in channels {
                let id = string(channel, "id")?;
                if !valid_slack_id(id, b"CGD") || !seen_ids.insert(id.to_owned()) {
                    return Err(PublicDiscoveryError::Incomplete);
                }
                if seen_ids.len() > self.limits.max_channels {
                    return Err(PublicDiscoveryError::Capacity);
                }
                match classify(channel, self.scope.team_id(), self.private)? {
                    Classified::Public => {
                        result.eligible_channel_ids.insert(id.to_owned());
                    }
                    Classified::PrivateMember => {
                        result.eligible_private_channel_ids.insert(id.to_owned());
                    }
                    Classified::Excluded(reason) => {
                        result
                            .excluded
                            .entry(reason)
                            .or_default()
                            .insert(id.to_owned());
                    }
                }
            }
            let metadata = page
                .get("response_metadata")
                .filter(|value| value.is_object())
                .ok_or(PublicDiscoveryError::Incomplete)?;
            let next = metadata
                .get("next_cursor")
                .and_then(Value::as_str)
                .ok_or(PublicDiscoveryError::Incomplete)?;
            if let Some(has_more) = page.get("has_more")
                && has_more.as_bool() != Some(!next.is_empty())
            {
                return Err(PublicDiscoveryError::Incomplete);
            }
            if next.is_empty() {
                break;
            }
            if !valid_cursor(next) || !seen_cursors.insert(next.to_owned()) {
                return Err(PublicDiscoveryError::Incomplete);
            }
            cursor = Some(next.to_owned());
        }
        Ok(result)
    }
}

fn string<'a>(value: &'a Value, key: &str) -> Result<&'a str, PublicDiscoveryError> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .ok_or(PublicDiscoveryError::Incomplete)
}

fn flag(value: &Value, key: &str) -> Result<bool, PublicDiscoveryError> {
    value
        .get(key)
        .and_then(Value::as_bool)
        .ok_or(PublicDiscoveryError::Incomplete)
}

fn valid_cursor(cursor: &str) -> bool {
    !cursor.is_empty() && cursor.len() <= 4096 && cursor.bytes().all(|byte| byte.is_ascii_graphic())
}

fn reject_partial(value: &Value) -> Result<(), PublicDiscoveryError> {
    if value
        .get("is_limited")
        .is_some_and(|flag| flag.as_bool() != Some(false))
        || value.get("warning").is_some()
    {
        return Err(PublicDiscoveryError::Incomplete);
    }
    if let Some(metadata) = value.get("response_metadata") {
        if !metadata.is_object() {
            return Err(PublicDiscoveryError::Incomplete);
        }
        for name in ["warnings", "messages"] {
            if metadata
                .get(name)
                .is_some_and(|warnings| !warnings.as_array().is_some_and(Vec::is_empty))
            {
                return Err(PublicDiscoveryError::Incomplete);
            }
        }
    }
    Ok(())
}

fn classify(
    channel: &Value,
    expected_team: &str,
    private: PrivateDiscovery,
) -> Result<Classified, PublicDiscoveryError> {
    // Parse ALL safety flags first. Even an excluded channel with unknown flags
    // cannot turn a partial/ambiguous response into a complete snapshot.
    let public = flag(channel, "is_channel")?;
    let group = flag(channel, "is_group")?;
    let private_flag = flag(channel, "is_private")?;
    let im = flag(channel, "is_im")?;
    let mpim = flag(channel, "is_mpim")?;
    let archived = flag(channel, "is_archived")?;
    let shared = flag(channel, "is_shared")?;
    let external = flag(channel, "is_ext_shared")?;
    let org = flag(channel, "is_org_shared")?;
    let member = flag(channel, "is_member")?;
    let team = channel
        .get("context_team_id")
        .or_else(|| channel.get("team_id"))
        .and_then(Value::as_str)
        .filter(|id| valid_slack_id(id, b"T"))
        .ok_or(PublicDiscoveryError::Incomplete)?;
    // A second explicit team field must agree; contradictory metadata is partial.
    for name in ["team_id", "context_team_id"] {
        if let Some(value) = channel.get(name)
            && value.as_str() != Some(team)
        {
            return Err(PublicDiscoveryError::Incomplete);
        }
    }
    let id = string(channel, "id")?;
    use PublicChannelExclusion as Reason;
    let excluded = |reason: Reason| Ok(Classified::Excluded(reason));
    if team != expected_team {
        return excluded(Reason::OtherTeam);
    }
    if im {
        return excluded(Reason::DirectMessage);
    }
    if mpim {
        return excluded(Reason::MultiPartyDirectMessage);
    }
    if private_flag {
        // Private channels are never public. Off (the default) keeps the
        // previous exclusion. Enabled admits only the bot-member shape below.
        if private == PrivateDiscovery::Off {
            return excluded(Reason::Private);
        }
        // Slack reports a private channel as is_channel=true, is_group=false, and a
        // legacy private group as is_group=true, is_channel=false. Exactly one of the
        // two markers must be set; both or neither is a contradictory shape.
        if public == group {
            return excluded(Reason::PrivateShapeMismatch);
        }
        if !id.starts_with('C') {
            return excluded(Reason::PrivateLegacyId);
        }
        if archived {
            return excluded(Reason::Archived);
        }
        if external {
            return excluded(Reason::ExternalShared);
        }
        if org {
            return excluded(Reason::OrganizationShared);
        }
        if shared {
            return excluded(Reason::Shared);
        }
        if !member {
            return excluded(Reason::BotNotMember);
        }
        return Ok(Classified::PrivateMember);
    }
    if !public || group || !id.starts_with('C') {
        return excluded(Reason::NotPublicChannel);
    }
    if archived {
        return excluded(Reason::Archived);
    }
    if external {
        return excluded(Reason::ExternalShared);
    }
    if org {
        return excluded(Reason::OrganizationShared);
    }
    if shared {
        return excluded(Reason::Shared);
    }
    if !member {
        return excluded(Reason::BotNotMember);
    }
    Ok(Classified::Public)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{collections::VecDeque, sync::Mutex};

    struct FakeTransport {
        replies: Mutex<VecDeque<Result<PublicDiscoveryHttpResponse, PublicDiscoveryError>>>,
        requests: Mutex<Vec<PublicDiscoveryRequest>>,
    }

    #[async_trait]
    impl PublicDiscoveryTransport for FakeTransport {
        async fn execute(
            &self,
            request: PublicDiscoveryRequest,
        ) -> Result<PublicDiscoveryHttpResponse, PublicDiscoveryError> {
            self.requests.lock().unwrap().push(request);
            self.replies
                .lock()
                .unwrap()
                .pop_front()
                .expect("synthetic response required")
        }
    }

    fn response(value: Value) -> Result<PublicDiscoveryHttpResponse, PublicDiscoveryError> {
        PublicDiscoveryHttpResponse::new(200, None, serde_json::to_vec(&value).unwrap())
    }

    fn auth() -> Result<PublicDiscoveryHttpResponse, PublicDiscoveryError> {
        response(
            json!({"ok":true,"team_id":"T123","url":"https://synthetic.slack.com/",
            "bot_id":"B123","user_id":"U123"}),
        )
    }

    fn channel(id: &str) -> Value {
        json!({"id":id,"context_team_id":"T123","is_channel":true,"is_group":false,
            "is_private":false,"is_im":false,"is_mpim":false,"is_archived":false,
            "is_shared":false,"is_ext_shared":false,"is_org_shared":false,"is_member":true,
            "name":"not-exported","topic":{"value":"not-exported-topic"},
            "purpose":{"value":"not-exported-purpose"}})
    }

    fn page(
        channels: Vec<Value>,
        next: &str,
    ) -> Result<PublicDiscoveryHttpResponse, PublicDiscoveryError> {
        response(json!({"ok":true,"channels":channels,"response_metadata":{"next_cursor":next}}))
    }

    fn discovery(
        replies: Vec<Result<PublicDiscoveryHttpResponse, PublicDiscoveryError>>,
        limits: PublicDiscoveryLimits,
    ) -> (PublicChannelDiscovery, Arc<FakeTransport>) {
        let transport = Arc::new(FakeTransport {
            replies: Mutex::new(replies.into()),
            requests: Mutex::new(Vec::new()),
        });
        let source = PublicChannelDiscovery::new(
            PublicDiscoveryScope::new(Uuid::from_u128(1), "synthetic".into(), "T123".into())
                .unwrap(),
            limits,
            transport.clone(),
        )
        .unwrap();
        (source, transport)
    }

    #[tokio::test]
    async fn complete_pages_export_only_ids_and_exclude_nonmembers_without_join() {
        let mut excluded = channel("C999");
        excluded["is_member"] = false.into();
        let (source, transport) = discovery(
            vec![
                auth(),
                page(vec![channel("C123")], "next-1"),
                page(vec![channel("C456"), excluded], ""),
            ],
            PublicDiscoveryLimits::default(),
        );
        let result = source.discover().await.unwrap();
        assert_eq!(result.pages(), 2);
        assert_eq!(
            result.eligible_channel_ids(),
            &BTreeSet::from(["C123".into(), "C456".into()])
        );
        assert_eq!(
            result
                .excluded_reason_counts()
                .get(&PublicChannelExclusion::BotNotMember),
            Some(&1)
        );
        assert!(
            result.excluded_channel_ids()[&PublicChannelExclusion::BotNotMember].contains("C999")
        );
        assert!(!format!("{result:?}").contains("not-exported"));
        assert_eq!(
            *transport.requests.lock().unwrap(),
            vec![
                PublicDiscoveryRequest::AuthTest,
                PublicDiscoveryRequest::ConversationsList {
                    cursor: None,
                    private: false,
                },
                PublicDiscoveryRequest::ConversationsList {
                    cursor: Some("next-1".into()),
                    private: false,
                }
            ]
        );
        // The request enum cannot express join/history/replies/write requests.
        assert!(
            transport
                .requests
                .lock()
                .unwrap()
                .iter()
                .all(|request| matches!(
                    request.method(),
                    SlackMethod::AuthTest | SlackMethod::ConversationsList
                ))
        );
    }

    #[tokio::test]
    async fn synthetic_140_members_and_12_nonmembers_are_disjoint() {
        let mut channels: Vec<_> = (0..140).map(|i| channel(&format!("C{i:08}"))).collect();
        for i in 140..152 {
            let mut excluded = channel(&format!("C{i:08}"));
            excluded["is_member"] = false.into();
            channels.push(excluded);
        }
        let (source, _) = discovery(
            vec![auth(), page(channels, "")],
            PublicDiscoveryLimits::default(),
        );
        let result = source.discover().await.unwrap();
        assert_eq!(result.eligible_channel_ids().len(), 140);
        let excluded = &result.excluded_channel_ids()[&PublicChannelExclusion::BotNotMember];
        assert_eq!(excluded.len(), 12);
        assert!(excluded.is_disjoint(result.eligible_channel_ids()));
    }

    #[test]
    fn classification_requires_every_flag_even_for_excluded_channels() {
        use PublicChannelExclusion as Reason;
        for (name, value, reason) in [
            ("context_team_id", json!("T999"), Reason::OtherTeam),
            ("is_im", json!(true), Reason::DirectMessage),
            ("is_mpim", json!(true), Reason::MultiPartyDirectMessage),
            ("is_private", json!(true), Reason::Private),
            ("is_channel", json!(false), Reason::NotPublicChannel),
            ("is_archived", json!(true), Reason::Archived),
            ("is_ext_shared", json!(true), Reason::ExternalShared),
            ("is_org_shared", json!(true), Reason::OrganizationShared),
            ("is_shared", json!(true), Reason::Shared),
            ("is_member", json!(false), Reason::BotNotMember),
        ] {
            let mut candidate = channel("C123");
            candidate[name] = value;
            assert_eq!(
                classify(&candidate, "T123", PrivateDiscovery::Off),
                Ok(Classified::Excluded(reason))
            );
        }
        for name in [
            "is_channel",
            "is_group",
            "is_private",
            "is_im",
            "is_mpim",
            "is_archived",
            "is_shared",
            "is_ext_shared",
            "is_org_shared",
            "is_member",
        ] {
            let mut candidate = channel("C123");
            candidate["is_member"] = false.into();
            candidate.as_object_mut().unwrap().remove(name);
            assert_eq!(
                classify(&candidate, "T123", PrivateDiscovery::Off),
                Err(PublicDiscoveryError::Incomplete)
            );
        }
    }

    #[tokio::test]
    async fn page_limits_failure_unknown_flags_and_429_never_return_complete_result() {
        let cases = vec![
            vec![
                auth(),
                page(vec![channel("C123")], "next"),
                Err(PublicDiscoveryError::Unavailable),
            ],
            vec![
                auth(),
                page(vec![channel("C123")], "next"),
                PublicDiscoveryHttpResponse::new(429, Some(Duration::from_secs(120)), Vec::new()),
            ],
            vec![
                auth(),
                page(vec![channel("C123")], "next"),
                page(vec![channel("C123")], ""),
            ],
            vec![
                auth(),
                page(vec![channel("C123")], "next"),
                page(vec![channel("C456")], "next"),
            ],
        ];
        for replies in cases {
            let (source, _) = discovery(replies, PublicDiscoveryLimits::default());
            assert!(source.discover().await.is_err());
        }
        let (source, transport) = discovery(
            vec![auth(), page(vec![channel("C123")], "next")],
            PublicDiscoveryLimits {
                max_pages: 1,
                ..PublicDiscoveryLimits::default()
            },
        );
        assert!(matches!(
            source.discover().await,
            Err(PublicDiscoveryError::Incomplete)
        ));
        assert_eq!(transport.requests.lock().unwrap().len(), 2);
        let mut unknown = channel("C456");
        unknown.as_object_mut().unwrap().remove("is_ext_shared");
        let (source, _) = discovery(
            vec![
                auth(),
                page(vec![channel("C123")], "next"),
                page(vec![unknown], ""),
            ],
            PublicDiscoveryLimits::default(),
        );
        assert!(matches!(
            source.discover().await,
            Err(PublicDiscoveryError::Incomplete)
        ));
    }

    #[tokio::test]
    async fn partial_metadata_and_wrong_bot_identity_fail_closed() {
        for value in [
            json!({"ok":true,"channels":[],"response_metadata":{}}),
            json!({"ok":true,"channels":[],"response_metadata":{"next_cursor":"","warnings":["partial"]}}),
            json!({"ok":true,"channels":[],"response_metadata":{"next_cursor":""},"is_limited":true}),
            json!({"ok":true,"channels":[],"response_metadata":{"next_cursor":""},"has_more":true}),
        ] {
            let (source, _) = discovery(
                vec![auth(), response(value)],
                PublicDiscoveryLimits::default(),
            );
            assert!(matches!(
                source.discover().await,
                Err(PublicDiscoveryError::Incomplete)
            ));
        }
        for value in [
            json!({"ok":true,"team_id":"T999","url":"https://synthetic.slack.com/","bot_id":"B123","user_id":"U123"}),
            json!({"ok":true,"team_id":"T123","url":"https://other.slack.com/","bot_id":"B123","user_id":"U123"}),
            json!({"ok":true,"team_id":"T123","url":"https://synthetic.slack.com/","bot_id":"U123","user_id":"U123"}),
        ] {
            let (source, transport) =
                discovery(vec![response(value)], PublicDiscoveryLimits::default());
            assert!(matches!(
                source.discover().await,
                Err(PublicDiscoveryError::ScopeRejected)
            ));
            assert_eq!(transport.requests.lock().unwrap().len(), 1);
        }
    }
}

#[cfg(test)]
mod private_acquisition_tests {
    use super::*;
    use serde_json::json;
    use std::{collections::VecDeque, sync::Mutex};

    struct Scripted {
        replies: Mutex<VecDeque<Result<PublicDiscoveryHttpResponse, PublicDiscoveryError>>>,
        requests: Mutex<Vec<PublicDiscoveryRequest>>,
    }

    #[async_trait]
    impl PublicDiscoveryTransport for Scripted {
        async fn execute(
            &self,
            request: PublicDiscoveryRequest,
        ) -> Result<PublicDiscoveryHttpResponse, PublicDiscoveryError> {
            self.requests.lock().unwrap().push(request);
            self.replies
                .lock()
                .unwrap()
                .pop_front()
                .expect("scripted reply")
        }
    }

    fn reply(value: Value) -> Result<PublicDiscoveryHttpResponse, PublicDiscoveryError> {
        PublicDiscoveryHttpResponse::new(200, None, serde_json::to_vec(&value).unwrap())
    }

    fn auth() -> Result<PublicDiscoveryHttpResponse, PublicDiscoveryError> {
        reply(
            json!({"ok":true,"team_id":"T123","url":"https://synthetic.slack.com/",
            "bot_id":"B0SYNTH0001","user_id":"UW0SYNTH001"}),
        )
    }

    fn public(id: &str) -> Value {
        json!({"id":id,"context_team_id":"T123","is_channel":true,"is_group":false,
            "is_private":false,"is_im":false,"is_mpim":false,"is_archived":false,
            "is_shared":false,"is_ext_shared":false,"is_org_shared":false,"is_member":true})
    }

    fn private_member(id: &str) -> Value {
        json!({"id":id,"context_team_id":"T123","is_channel":false,"is_group":true,
            "is_private":true,"is_im":false,"is_mpim":false,"is_archived":false,
            "is_shared":false,"is_ext_shared":false,"is_org_shared":false,"is_member":true})
    }

    fn private_non_member(id: &str) -> Value {
        let mut value = private_member(id);
        value["is_member"] = false.into();
        value
    }

    fn page(channels: Vec<Value>) -> Result<PublicDiscoveryHttpResponse, PublicDiscoveryError> {
        reply(json!({"ok":true,"channels":channels,"response_metadata":{"next_cursor":""}}))
    }

    fn run(
        private: PrivateDiscovery,
        replies: Vec<Result<PublicDiscoveryHttpResponse, PublicDiscoveryError>>,
    ) -> (
        Result<CompletePublicDiscovery, PublicDiscoveryError>,
        Vec<PublicDiscoveryRequest>,
    ) {
        let transport = Arc::new(Scripted {
            replies: Mutex::new(replies.into()),
            requests: Mutex::new(Vec::new()),
        });
        let source = PublicChannelDiscovery::new(
            PublicDiscoveryScope::new(Uuid::from_u128(1), "synthetic".into(), "T123".into())
                .unwrap(),
            PublicDiscoveryLimits::default(),
            transport.clone(),
        )
        .unwrap()
        .with_private_discovery(private);
        let result = futures_block_on(source.discover());
        let requests = transport.requests.lock().unwrap().clone();
        (result, requests)
    }

    fn futures_block_on<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(future)
    }

    #[test]
    fn default_discovery_never_requests_or_admits_private_channels() {
        let (result, requests) = run(
            PrivateDiscovery::Off,
            vec![
                auth(),
                page(vec![public("C0PUBLIC001"), private_member("C0PRIVATE01")]),
            ],
        );
        let complete = result.unwrap();
        assert!(complete.eligible_private_channel_ids().is_empty());
        assert!(complete.eligible_channel_ids().contains("C0PUBLIC001"));
        assert_eq!(
            complete
                .excluded_channel_ids()
                .get(&PublicChannelExclusion::Private)
                .map(|ids| ids.len()),
            Some(1)
        );
        assert!(requests.iter().all(|request| matches!(
            request,
            PublicDiscoveryRequest::AuthTest
                | PublicDiscoveryRequest::ConversationsList { private: false, .. }
        )));
    }

    #[test]
    fn enabled_discovery_puts_bot_member_private_channels_in_their_own_set() {
        let (result, requests) = run(
            PrivateDiscovery::BotMemberPrivateChannels,
            vec![
                auth(),
                page(vec![
                    public("C0PUBLIC001"),
                    private_member("C0PRIVATE01"),
                    private_non_member("C0PRIVATE02"),
                ]),
            ],
        );
        let complete = result.unwrap();
        assert_eq!(
            complete
                .eligible_private_channel_ids()
                .iter()
                .collect::<Vec<_>>(),
            vec!["C0PRIVATE01"]
        );
        assert!(complete.eligible_channel_ids().contains("C0PUBLIC001"));
        assert!(!complete.eligible_channel_ids().contains("C0PRIVATE01"));
        assert_eq!(
            complete
                .excluded_channel_ids()
                .get(&PublicChannelExclusion::BotNotMember)
                .map(|ids| ids.iter().cloned().collect::<Vec<_>>()),
            Some(vec!["C0PRIVATE02".to_owned()])
        );
        assert!(requests.iter().any(|request| matches!(
            request,
            PublicDiscoveryRequest::ConversationsList { private: true, .. }
        )));
    }
}

#[cfg(test)]
mod private_mode_tests {
    use super::*;
    use serde_json::json;

    fn public(id: &str) -> Value {
        json!({"id":id,"context_team_id":"T123","is_channel":true,"is_group":false,
            "is_private":false,"is_im":false,"is_mpim":false,"is_archived":false,
            "is_shared":false,"is_ext_shared":false,"is_org_shared":false,"is_member":true})
    }

    /// Slack's shape for a private channel: group + private, never channel.
    fn private(id: &str) -> Value {
        json!({"id":id,"context_team_id":"T123","is_channel":false,"is_group":true,
            "is_private":true,"is_im":false,"is_mpim":false,"is_archived":false,
            "is_shared":false,"is_ext_shared":false,"is_org_shared":false,"is_member":true})
    }

    fn with(mut value: Value, overrides: &[(&str, Value)]) -> Value {
        for (name, override_value) in overrides {
            value[*name] = override_value.clone();
        }
        value
    }

    #[test]
    fn types_parameter_adds_private_only_in_the_explicit_mode() {
        assert_eq!(conversation_types(false), "public_channel");
        assert_eq!(conversation_types(true), "public_channel,private_channel");
    }

    #[test]
    fn private_channels_are_refused_unless_the_mode_is_enabled() {
        assert_eq!(
            classify(&private("C0PRIVATE01"), "T123", PrivateDiscovery::Off),
            Ok(Classified::Excluded(PublicChannelExclusion::Private))
        );
    }

    #[test]
    fn bot_member_private_group_is_eligible_only_when_enabled() {
        assert_eq!(
            classify(
                &private("C0PRIVATE01"),
                "T123",
                PrivateDiscovery::BotMemberPrivateChannels
            ),
            Ok(Classified::PrivateMember)
        );
    }

    #[test]
    fn private_non_member_and_unsafe_flags_are_excluded_with_reasons() {
        use PublicChannelExclusion as Reason;
        let mode = PrivateDiscovery::BotMemberPrivateChannels;
        let cases: Vec<(&str, Value, Reason)> = vec![
            ("is_member", json!(false), Reason::BotNotMember),
            ("is_archived", json!(true), Reason::Archived),
            ("is_shared", json!(true), Reason::Shared),
            ("is_ext_shared", json!(true), Reason::ExternalShared),
            ("is_org_shared", json!(true), Reason::OrganizationShared),
            ("context_team_id", json!("T999"), Reason::OtherTeam),
            ("is_im", json!(true), Reason::DirectMessage),
            ("is_mpim", json!(true), Reason::MultiPartyDirectMessage),
            ("is_group", json!(false), Reason::PrivateShapeMismatch),
            ("is_channel", json!(true), Reason::PrivateShapeMismatch),
        ];
        for (name, value, reason) in cases {
            let candidate = with(private("C0PRIVATE01"), &[(name, value)]);
            assert_eq!(
                classify(&candidate, "T123", mode),
                Ok(Classified::Excluded(reason)),
                "flag {name}"
            );
        }
    }

    #[test]
    fn legacy_g_prefixed_private_id_is_refused_even_when_otherwise_safe() {
        assert_eq!(
            classify(
                &private("G0PRIVATE01"),
                "T123",
                PrivateDiscovery::BotMemberPrivateChannels
            ),
            Ok(Classified::Excluded(
                PublicChannelExclusion::PrivateLegacyId
            ))
        );
    }

    #[test]
    fn every_safety_flag_is_still_required_for_private_channels() {
        for name in [
            "is_channel",
            "is_group",
            "is_private",
            "is_im",
            "is_mpim",
            "is_archived",
            "is_shared",
            "is_ext_shared",
            "is_org_shared",
            "is_member",
        ] {
            let mut candidate = private("C0PRIVATE01");
            candidate.as_object_mut().unwrap().remove(name);
            assert_eq!(
                classify(
                    &candidate,
                    "T123",
                    PrivateDiscovery::BotMemberPrivateChannels
                ),
                Err(PublicDiscoveryError::Incomplete),
                "missing {name}"
            );
        }
    }

    #[test]
    fn public_rules_are_unchanged_when_private_mode_is_enabled() {
        let mode = PrivateDiscovery::BotMemberPrivateChannels;
        assert_eq!(
            classify(&public("C0PUBLIC001"), "T123", mode),
            Ok(Classified::Public)
        );
        // A public-looking channel with a group marker is never a private member.
        let group_public = with(public("C0PUBLIC002"), &[("is_group", json!(true))]);
        assert_eq!(
            classify(&group_public, "T123", mode),
            Ok(Classified::Excluded(
                PublicChannelExclusion::NotPublicChannel
            ))
        );
        let archived_public = with(public("C0PUBLIC003"), &[("is_archived", json!(true))]);
        assert_eq!(
            classify(&archived_public, "T123", mode),
            Ok(Classified::Excluded(PublicChannelExclusion::Archived))
        );
    }

    /// The shape Slack actually returns for a private channel: channel + private,
    /// never group.
    fn private_channel(id: &str) -> Value {
        with(
            private(id),
            &[("is_channel", json!(true)), ("is_group", json!(false))],
        )
    }

    #[test]
    fn real_private_channel_shape_is_eligible_only_when_the_bot_is_a_member() {
        assert_eq!(
            classify(
                &private_channel("C0PRIVATE01"),
                "T123",
                PrivateDiscovery::BotMemberPrivateChannels
            ),
            Ok(Classified::PrivateMember)
        );
        assert_eq!(
            classify(
                &with(
                    private_channel("C0PRIVATE02"),
                    &[("is_member", json!(false))]
                ),
                "T123",
                PrivateDiscovery::BotMemberPrivateChannels
            ),
            Ok(Classified::Excluded(PublicChannelExclusion::BotNotMember))
        );
        assert_eq!(
            classify(
                &private_channel("C0PRIVATE03"),
                "T123",
                PrivateDiscovery::Off
            ),
            Ok(Classified::Excluded(PublicChannelExclusion::Private))
        );
    }

    #[test]
    fn real_private_channel_shape_keeps_every_exclusion_reason() {
        use PublicChannelExclusion as Reason;
        let mode = PrivateDiscovery::BotMemberPrivateChannels;
        let cases: Vec<(&str, Value, Reason)> = vec![
            ("is_archived", json!(true), Reason::Archived),
            ("is_shared", json!(true), Reason::Shared),
            ("is_ext_shared", json!(true), Reason::ExternalShared),
            ("is_org_shared", json!(true), Reason::OrganizationShared),
            ("context_team_id", json!("T999"), Reason::OtherTeam),
            ("is_im", json!(true), Reason::DirectMessage),
            ("is_mpim", json!(true), Reason::MultiPartyDirectMessage),
        ];
        for (name, value, reason) in cases {
            let candidate = with(private_channel("C0PRIVATE01"), &[(name, value)]);
            assert_eq!(
                classify(&candidate, "T123", mode),
                Ok(Classified::Excluded(reason)),
                "flag {name}"
            );
        }
    }

    #[test]
    fn real_private_channel_shape_with_a_legacy_g_id_is_refused() {
        assert_eq!(
            classify(
                &private_channel("G0PRIVATE01"),
                "T123",
                PrivateDiscovery::BotMemberPrivateChannels
            ),
            Ok(Classified::Excluded(
                PublicChannelExclusion::PrivateLegacyId
            ))
        );
    }

    #[test]
    fn private_shape_with_both_or_neither_marker_is_a_shape_mismatch() {
        let mode = PrivateDiscovery::BotMemberPrivateChannels;
        let both_markers = with(private_channel("C0PRIVATE01"), &[("is_group", json!(true))]);
        let neither_marker = with(
            private_channel("C0PRIVATE01"),
            &[("is_channel", json!(false))],
        );
        for candidate in [both_markers, neither_marker] {
            assert_eq!(
                classify(&candidate, "T123", mode),
                Ok(Classified::Excluded(
                    PublicChannelExclusion::PrivateShapeMismatch
                ))
            );
        }
    }
}
