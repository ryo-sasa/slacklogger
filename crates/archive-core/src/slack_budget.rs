//! Shared method-budget contract. No token, HTTP, database, or worker fairness.

use std::{fmt, time::Duration};

use async_trait::async_trait;
use uuid::Uuid;

use crate::membership::valid_slack_id;

/// Closed, read-only method allowlist. The order is the policy array order.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
#[repr(usize)]
pub enum SlackMethod {
    AuthTest,
    ConversationsList,
    ConversationsInfo,
    ConversationsMembers,
    ConversationsHistory,
    ConversationsReplies,
    UsersList,
    UsersInfo,
}

impl SlackMethod {
    pub const ALL: [Self; 8] = [
        Self::AuthTest,
        Self::ConversationsList,
        Self::ConversationsInfo,
        Self::ConversationsMembers,
        Self::ConversationsHistory,
        Self::ConversationsReplies,
        Self::UsersList,
        Self::UsersInfo,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AuthTest => "auth.test",
            Self::ConversationsList => "conversations.list",
            Self::ConversationsInfo => "conversations.info",
            Self::ConversationsMembers => "conversations.members",
            Self::ConversationsHistory => "conversations.history",
            Self::ConversationsReplies => "conversations.replies",
            Self::UsersList => "users.list",
            Self::UsersInfo => "users.info",
        }
    }

    pub fn from_endpoint(endpoint: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|method| method.as_str() == endpoint)
    }
}

#[derive(Clone, Eq, PartialEq)]
pub struct SlackBudgetScope {
    workspace_id: Uuid,
    team_id: String,
}

impl SlackBudgetScope {
    pub fn new(workspace_id: Uuid, team_id: String) -> Result<Self, SlackBudgetError> {
        if workspace_id.is_nil() || !valid_slack_id(&team_id, b"T") {
            return Err(SlackBudgetError::Configuration);
        }
        Ok(Self {
            workspace_id,
            team_id,
        })
    }

    pub fn workspace_id(&self) -> Uuid {
        self.workspace_id
    }

    pub fn team_id(&self) -> &str {
        &self.team_id
    }
}

impl fmt::Debug for SlackBudgetScope {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("SlackBudgetScope(REDACTED)")
    }
}

/// Injectable scheduling policy, NOT a statement about Slack's actual quotas.
/// Positive millisecond spacings are required for every allowlisted method.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SlackMethodPolicy([u64; 8]);

impl SlackMethodPolicy {
    pub fn new(intervals_ms: [u64; 8]) -> Result<Self, SlackBudgetError> {
        if intervals_ms
            .iter()
            .any(|ms| *ms == 0 || *ms > MAX_BUDGET_DELAY_MS)
        {
            return Err(SlackBudgetError::Configuration);
        }
        Ok(Self(intervals_ms))
    }

    pub fn minimum_interval_ms(self, method: SlackMethod) -> u64 {
        self.0[method as usize]
    }
}

// All current source scheduling contracts can preserve u32 delta-seconds.
// Larger deadlines are blocked, never truncated or replaced with a default.
pub const MAX_BUDGET_DELAY_MS: u64 = u32::MAX as u64 * 1000;

pub fn budget_delay_ms(delay: Duration) -> Result<u64, SlackBudgetError> {
    let ms = delay.as_nanos().div_ceil(1_000_000);
    if ms == 0 || ms > u128::from(MAX_BUDGET_DELAY_MS) {
        return Err(SlackBudgetError::Configuration);
    }
    Ok(ms as u64)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BudgetDecision {
    Granted,
    /// No future request slot has been reserved. Retry must call reserve again.
    Deferred {
        retry_after: Duration,
    },
    /// Sticky until explicit administrator intervention; no automatic retry.
    Blocked,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SlackBudgetError {
    Configuration,
    Unavailable,
}

impl fmt::Display for SlackBudgetError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Configuration => "slack_budget_configuration_invalid",
            Self::Unavailable => "slack_budget_unavailable",
        })
    }
}

impl std::error::Error for SlackBudgetError {}

/// Instances bind one exact workspace/team; tokens and channel IDs are not keys.
/// A grant is durably consumed BEFORE HTTP. Never hold a DB transaction while
/// sleeping or sending HTTP. Failure to persist a wait/block must return error.
#[async_trait]
pub trait SlackRequestBudget: Send + Sync {
    fn scope(&self) -> &SlackBudgetScope;

    async fn reserve(
        &self,
        method: SlackMethod,
        minimum_interval_ms: u64,
    ) -> Result<BudgetDecision, SlackBudgetError>;

    async fn defer(
        &self,
        method: SlackMethod,
        retry_after: Duration,
    ) -> Result<(), SlackBudgetError>;

    async fn block(&self, method: SlackMethod) -> Result<(), SlackBudgetError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closed_methods_and_positive_policy() {
        for method in SlackMethod::ALL {
            assert_eq!(SlackMethod::from_endpoint(method.as_str()), Some(method));
        }
        for endpoint in [
            "conversations.join",
            "chat.postMessage",
            "users.profile.set",
            "",
        ] {
            assert_eq!(SlackMethod::from_endpoint(endpoint), None);
        }
        assert!(SlackMethodPolicy::new([0; 8]).is_err());
        assert!(SlackMethodPolicy::new([MAX_BUDGET_DELAY_MS + 1; 8]).is_err());
        let policy = SlackMethodPolicy::new([1000; 8]).unwrap();
        assert_eq!(policy.minimum_interval_ms(SlackMethod::UsersInfo), 1000);
    }

    #[test]
    fn delay_rounds_up_without_truncating_and_scope_is_exact() {
        assert_eq!(budget_delay_ms(Duration::from_nanos(1)), Ok(1));
        assert!(budget_delay_ms(Duration::ZERO).is_err());
        assert!(budget_delay_ms(Duration::from_secs(u64::MAX)).is_err());
        assert_eq!(
            budget_delay_ms(Duration::from_secs(u32::MAX.into())),
            Ok(MAX_BUDGET_DELAY_MS)
        );
        assert!(SlackBudgetScope::new(Uuid::nil(), "T123".into()).is_err());
        assert!(SlackBudgetScope::new(Uuid::from_u128(1), "T_INVALID".into()).is_err());
    }
}
