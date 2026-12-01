//! Server-side Slack identity verification and bounded login transactions.
//!
//! This library does not bind a listener or grant archive channel access.
//! Runtime integration must map a verified identity to its own authorized
//! principal/session and retain the API's membership and revocation checks.

pub mod credentials;
pub mod login;
pub mod oidc;
pub mod session;
pub mod web;

#[cfg(test)]
mod flow_tests;

use async_trait::async_trait;
use std::fmt;

pub const SLACK_ISSUER: &str = "https://slack.com";
pub const SLACK_AUTHORIZE_URL: &str = "https://slack.com/openid/connect/authorize";
pub const SLACK_TOKEN_URL: &str = "https://slack.com/api/openid.connect.token";
pub const SLACK_JWKS_URL: &str = "https://slack.com/openid/connect/keys";
pub const CALLBACK_PATH: &str = "/auth/slack/callback";

/// Safe error categories: never attach provider bodies, secrets, or raw errors.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum AuthError {
    #[error("auth_configuration_invalid")]
    Configuration,
    #[error("auth_credentials_invalid")]
    Credentials,
    #[error("auth_request_rejected")]
    Rejected,
    #[error("auth_provider_unavailable")]
    Unavailable,
    #[error("auth_capacity_exceeded")]
    Capacity,
}

/// Constructed only after signature/claims checks, never from browser JSON.
#[derive(Clone, Eq, PartialEq, Ord, PartialOrd)]
pub struct VerifiedSlackIdentity {
    pub(crate) team_id: String,
    pub(crate) user_id: String,
}

impl VerifiedSlackIdentity {
    pub fn team_id(&self) -> &str {
        &self.team_id
    }
    pub fn user_id(&self) -> &str {
        &self.user_id
    }

    #[cfg(test)]
    pub(crate) fn synthetic(team_id: &str, user_id: &str) -> Self {
        Self {
            team_id: team_id.into(),
            user_id: user_id.into(),
        }
    }
}

impl fmt::Debug for VerifiedSlackIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("VerifiedSlackIdentity([redacted])")
    }
}

#[async_trait]
pub trait IdentityProvider: Send + Sync {
    fn authorization_url(&self, state: &str, nonce: &str) -> Result<String, AuthError>;

    async fn verify_code(
        &self,
        code: &str,
        nonce: &str,
    ) -> Result<VerifiedSlackIdentity, AuthError>;
}
