//! Durable browser-session storage boundary. Implementations own admission,
//! expiry and revocation; the login transaction store is not a second authority.

use crate::{AuthError, VerifiedSlackIdentity};
use async_trait::async_trait;
use rand::RngCore;
use sha2::{Digest, Sha256};
use std::{fmt, time::Duration};
use uuid::Uuid;
use zeroize::Zeroizing;

/// Trusted storage output, never deserialized from browser input.
#[derive(Clone, Copy, Eq, PartialEq)]
pub struct BrowserSessionPrincipal {
    pub principal_id: Uuid,
    pub workspace_id: Uuid,
    pub identity_link_id: Uuid,
}

impl fmt::Debug for BrowserSessionPrincipal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("BrowserSessionPrincipal([redacted])")
    }
}

pub struct IssuedBrowserSession {
    secret: Zeroizing<String>,
    ttl: Duration,
}

impl IssuedBrowserSession {
    /// Storage must commit this secret's digest before returning this value.
    pub fn new(secret: Zeroizing<String>, ttl: Duration) -> Result<Self, AuthError> {
        session_digest(&secret)?;
        if ttl < Duration::from_secs(1) || ttl > Duration::from_secs(86400) {
            return Err(AuthError::Configuration);
        }
        Ok(Self { secret, ttl })
    }

    pub fn secret(&self) -> &str {
        &self.secret
    }
    pub fn ttl(&self) -> Duration {
        self.ttl
    }
}

impl fmt::Debug for IssuedBrowserSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("IssuedBrowserSession([redacted])")
    }
}

/// Lifetime bounds of an extended session for a non-browser (AI) client.
/// Browser-login sessions stay within 1..=86400 seconds, so a session whose
/// lifetime exceeds `BROWSER_LOGIN_MAX_LIFETIME` was not created by a browser
/// login and may not mint another extended session.
pub const EXTENDED_SESSION_MIN_TTL: Duration = Duration::from_secs(2 * 86_400);
pub const EXTENDED_SESSION_MAX_TTL: Duration = Duration::from_secs(90 * 86_400);
pub const BROWSER_LOGIN_MAX_LIFETIME: Duration = Duration::from_secs(86_400 + 3_600);

/// A long-lived session secret for a non-browser client, returned exactly once.
pub struct IssuedExtendedSession {
    secret: Zeroizing<String>,
    expires_at: String,
}

impl IssuedExtendedSession {
    /// Storage must commit this secret's digest before returning this value.
    pub fn new(secret: Zeroizing<String>, expires_at: String) -> Result<Self, AuthError> {
        session_digest(&secret)?;
        if expires_at.is_empty() || expires_at.len() > 64 {
            return Err(AuthError::Unavailable);
        }
        Ok(Self { secret, expires_at })
    }

    pub fn secret(&self) -> &str {
        &self.secret
    }

    /// UTC, RFC 3339 with whole seconds (for example `2027-02-06T08:00:00Z`).
    pub fn expires_at(&self) -> &str {
        &self.expires_at
    }
}

impl fmt::Debug for IssuedExtendedSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("IssuedExtendedSession([redacted])")
    }
}

/// Validate an extended-session lifetime and return whole seconds.
pub fn extended_ttl_seconds(ttl: Duration) -> Result<i64, AuthError> {
    if ttl < EXTENDED_SESSION_MIN_TTL || ttl > EXTENDED_SESSION_MAX_TTL {
        return Err(AuthError::Configuration);
    }
    Ok(ttl.as_secs() as i64)
}

pub fn new_session_secret() -> Zeroizing<String> {
    let mut bytes = Zeroizing::new([0_u8; 32]);
    rand::rng().fill_bytes(&mut *bytes);
    Zeroizing::new(hex::encode(bytes.as_slice()))
}

/// Same digest convention as existing PgStore sessions: exact UTF-8 bytes,
/// stored as 32 raw bytes, not the hex representation or decoded token bytes.
pub fn session_digest(secret: &str) -> Result<[u8; 32], AuthError> {
    if secret.len() != 64
        || !secret
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(AuthError::Rejected);
    }
    Ok(Sha256::digest(secret.as_bytes()).into())
}

#[async_trait]
pub trait BrowserSessionStore: Send + Sync {
    /// Final admission and INSERT must be atomic with administrative revocation.
    /// Never create identity links, memberships or collection permissions here.
    async fn issue(
        &self,
        identity: &VerifiedSlackIdentity,
        ttl: Duration,
    ) -> Result<IssuedBrowserSession, AuthError>;

    /// Recheck provenance, enabled identity/principal/workspace, allowlist,
    /// expiry and revocation every time. Legacy owner bearer rows are rejected.
    async fn authenticate(&self, digest: &[u8; 32]) -> Result<BrowserSessionPrincipal, AuthError>;

    async fn logout(&self, digest: &[u8; 32]) -> Result<(), AuthError>;
    /// Issue a long-lived session for a non-browser (AI) client on behalf of
    /// the caller. The caller must be a live, fully admitted session created by
    /// a browser login (lifetime within `BROWSER_LOGIN_MAX_LIFETIME`), so an
    /// extended session can never renew itself. The new row keeps the caller's
    /// identity link, workspace and policy generation; every later request is
    /// rechecked by `authenticate` exactly like a browser session.
    async fn issue_extended(
        &self,
        _caller: &[u8; 32],
        _ttl: Duration,
    ) -> Result<IssuedExtendedSession, AuthError> {
        Err(AuthError::Rejected)
    }
}
