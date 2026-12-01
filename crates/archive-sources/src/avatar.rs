//! Bounded profile lookup and credential-free image acquisition. No URL, body,
//! token, profile, or transport error is included in a printable error.

use crate::slack_api::{BudgetBinding, BudgetGateError};
use archive_core::slack_budget::{SlackMethod, SlackMethodPolicy, SlackRequestBudget};
use reqwest::{Client, Response, StatusCode, Url, header};
use serde::Deserialize;
use std::{sync::Arc, time::Duration};
use tokio::time::Instant;

const PROFILE_LIMIT: usize = 128 * 1024;
const IMAGE_LIMIT: usize = 256 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const IMAGE_TIMEOUT: Duration = Duration::from_secs(25);
const PROFILE_INTERVAL: Duration = Duration::from_secs(6);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SourceError {
    Configuration,
    Transport,
    /// Shared budget read/write failure is terminal for the worker, not a
    /// per-user image failure that can be skipped and retried with lost evidence.
    BudgetUnavailable,
    Response,
    Scope,
    Image,
    RateLimited {
        retry_after: Duration,
    },
    /// The shared budget deferred a `users.info` before any HTTP request was
    /// sent, so the same user may be retried after `retry_after`. Observed Slack
    /// 429 responses and verification keep using `RateLimited`.
    BudgetDeferred {
        retry_after: Duration,
    },
    // An unrepresentable/invalid server deadline must stop the process rather
    // than silently retry earlier than the server requested.
    RetryDeadline,
}

impl std::fmt::Display for SourceError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Configuration => "avatar_source_configuration_invalid",
            Self::Transport => "avatar_source_transport_failed",
            Self::BudgetUnavailable => "avatar_source_budget_unavailable",
            Self::Response => "avatar_source_response_invalid",
            Self::Scope => "avatar_source_scope_rejected",
            Self::Image => "avatar_source_image_rejected",
            Self::RateLimited { .. } => "avatar_source_rate_limited",
            Self::BudgetDeferred { .. } => "avatar_source_budget_deferred",
            Self::RetryDeadline => "avatar_source_retry_deadline_invalid",
        })
    }
}

impl std::error::Error for SourceError {}

/// MIME and transfer bounds have been checked; the storage boundary must still
/// validate the image bytes with its central image validator before persisting.
/// Deliberately no Debug implementation that could expose the image bytes.
pub struct FetchedAvatar {
    pub content_type: String,
    pub bytes: Vec<u8>,
}

/// Deliberately neither Debug nor Serialize. Image requests use a separate
/// client, with no bearer header, cookie store, proxy, or automatic redirects.
pub struct AvatarSource {
    api: Client,
    images: Client,
    authorization: header::HeaderValue,
    next_profile: Instant,
    budget: Option<BudgetBinding>,
}

impl AvatarSource {
    pub fn new(token: String) -> Result<Self, SourceError> {
        if !valid_token(token.as_bytes()) {
            return Err(SourceError::Configuration);
        }
        let mut authorization = header::HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| SourceError::Configuration)?;
        authorization.set_sensitive(true);
        Ok(Self {
            api: client()?,
            images: client()?,
            authorization,
            // Also pace the first request after taking the cross-process lock.
            next_profile: Instant::now() + PROFILE_INTERVAL,
            budget: None,
        })
    }

    pub fn with_budget(
        mut self,
        budget: Arc<dyn SlackRequestBudget>,
        policy: SlackMethodPolicy,
    ) -> Result<Self, SourceError> {
        self.budget = Some(BudgetBinding::new(budget, policy));
        Ok(self)
    }

    /// Called once after DB admission and before any users.info request.
    pub async fn verify_team(&self, team: &str) -> Result<(), SourceError> {
        if !slack_id(team, b'T') {
            return Err(SourceError::Configuration);
        }
        if let Some(budget) = &self.budget {
            if budget.team_id() != team {
                return Err(SourceError::Scope);
            }
            budget
                .reserve(SlackMethod::AuthTest)
                .await
                .map_err(budget_avatar_error)?;
        }
        let response = self
            .api
            .post("https://slack.com/api/auth.test")
            .header(header::AUTHORIZATION, self.authorization.clone())
            .header(header::ACCEPT, "application/json")
            .send()
            .await
            .map_err(|_| SourceError::Transport)?;
        let bytes = api_body(response, self.budget.as_ref(), SlackMethod::AuthTest).await?;
        #[derive(Deserialize)]
        struct Authentication {
            ok: bool,
            team_id: Option<String>,
        }
        let result: Authentication =
            serde_json::from_slice(&bytes).map_err(|_| SourceError::Response)?;
        if !result.ok || result.team_id.as_deref() != Some(team) {
            return Err(SourceError::Scope);
        }
        Ok(())
    }

    /// One profile request, followed by at most three image requests (two
    /// manually checked redirects). A 429 is returned without a hidden retry.
    pub async fn fetch(&mut self, user: &str) -> Result<FetchedAvatar, SourceError> {
        if !(slack_id(user, b'U') || slack_id(user, b'W')) {
            return Err(SourceError::Scope);
        }
        if let Some(budget) = &self.budget {
            budget
                .reserve(SlackMethod::UsersInfo)
                .await
                .map_err(budget_fetch_error)?;
        } else {
            tokio::time::sleep_until(self.next_profile).await;
            self.next_profile = Instant::now() + PROFILE_INTERVAL;
        }
        let response = self
            .api
            .get("https://slack.com/api/users.info")
            .header(header::AUTHORIZATION, self.authorization.clone())
            .header(header::ACCEPT, "application/json")
            .query(&[("user", user)])
            .send()
            .await
            .map_err(|_| SourceError::Transport)?;
        let bytes = api_body(response, self.budget.as_ref(), SlackMethod::UsersInfo).await?;
        let url = profile_image(&bytes, user)?;
        tokio::time::timeout(IMAGE_TIMEOUT, self.fetch_image(url))
            .await
            .map_err(|_| SourceError::Transport)?
    }

    async fn fetch_image(&self, mut url: Url) -> Result<FetchedAvatar, SourceError> {
        for hop in 0..=2 {
            let response = self
                .images
                .get(url.clone())
                .header(header::ACCEPT, "image/png,image/jpeg,image/gif,image/webp")
                .send()
                .await
                .map_err(|_| SourceError::Transport)?;
            if response.status() == StatusCode::TOO_MANY_REQUESTS {
                return Err(rate_limit(&response)?);
            }
            if matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
                if hop == 2 {
                    return Err(SourceError::Image);
                }
                let location = response
                    .headers()
                    .get(header::LOCATION)
                    .and_then(|value| value.to_str().ok())
                    .ok_or(SourceError::Image)?;
                // Absolute HTTPS locations only; relative and protocol-relative
                // redirects are intentionally unsupported, not broadly resolved.
                url = image_url(location)?;
                continue;
            }
            if response.status() != StatusCode::OK {
                return Err(SourceError::Image);
            }
            let mime = response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .ok_or(SourceError::Image)?
                .split(';')
                .next()
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            if !matches!(
                mime.as_str(),
                "image/png" | "image/jpeg" | "image/gif" | "image/webp"
            ) {
                return Err(SourceError::Image);
            }
            let bytes = bounded_body(response, IMAGE_LIMIT).await?;
            return Ok(FetchedAvatar {
                content_type: mime,
                bytes,
            });
        }
        Err(SourceError::Image)
    }
}

fn client() -> Result<Client, SourceError> {
    Client::builder()
        .https_only(true)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .timeout(REQUEST_TIMEOUT)
        .no_gzip()
        .no_brotli()
        .no_deflate()
        .no_zstd()
        .default_headers(header::HeaderMap::from_iter([(
            header::ACCEPT_ENCODING,
            header::HeaderValue::from_static("identity"),
        )]))
        .build()
        .map_err(|_| SourceError::Configuration)
}

pub fn valid_token(token: &[u8]) -> bool {
    !token.is_empty() && token.len() <= 4096 && token.iter().all(u8::is_ascii_graphic)
}

pub fn slack_id(value: &str, prefix: u8) -> bool {
    (2..=64).contains(&value.len())
        && value.as_bytes()[0] == prefix
        && value
            .bytes()
            .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
}

fn budget_avatar_error(error: BudgetGateError) -> SourceError {
    match error {
        BudgetGateError::Deferred(retry_after) => SourceError::RateLimited { retry_after },
        BudgetGateError::Blocked => SourceError::RetryDeadline,
        BudgetGateError::Unavailable => SourceError::BudgetUnavailable,
    }
}

/// Only the pre-request `users.info` reservation may be retried by the caller.
fn budget_fetch_error(error: BudgetGateError) -> SourceError {
    match error {
        BudgetGateError::Deferred(retry_after) => SourceError::BudgetDeferred { retry_after },
        other => budget_avatar_error(other),
    }
}

/// A shutdown barrier for already-observed Slack rate limits. Call before
/// closing the shared DB pool; errors remain fixed and contain no provider data.
pub async fn settle_budget(budget: &Arc<dyn SlackRequestBudget>) -> Result<(), SourceError> {
    BudgetBinding::settle_for(budget)
        .await
        .map_err(budget_avatar_error)
}

async fn api_body(
    response: Response,
    budget: Option<&BudgetBinding>,
    method: SlackMethod,
) -> Result<Vec<u8>, SourceError> {
    if response.status() == StatusCode::TOO_MANY_REQUESTS {
        if let Some(budget) = budget {
            let retry_after = budget
                .record_rate_limit(method, response.headers())
                .await
                .map_err(budget_avatar_error)?;
            return Err(SourceError::RateLimited { retry_after });
        }
        return Err(rate_limit(&response)?);
    }
    if response.status() != StatusCode::OK {
        return Err(SourceError::Response);
    }
    let headers = response.headers().clone();
    let body = bounded_body(response, PROFILE_LIMIT).await?;
    if let Some(budget) = budget
        && let Some(wait) = budget
            .observe_json_rate_limit(method, &body, &headers)
            .await
            .map_err(budget_avatar_error)?
    {
        return Err(budget_avatar_error(BudgetGateError::Deferred(wait)));
    }
    Ok(body)
}

async fn bounded_body(mut response: Response, limit: usize) -> Result<Vec<u8>, SourceError> {
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
        || response
            .headers()
            .get(header::CONTENT_ENCODING)
            .is_some_and(|value| value.as_bytes() != b"identity")
    {
        return Err(SourceError::Response);
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| SourceError::Transport)? {
        if chunk.len() > limit.saturating_sub(bytes.len()) {
            return Err(SourceError::Response);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn rate_limit(response: &Response) -> Result<SourceError, SourceError> {
    let value = response
        .headers()
        .get(header::RETRY_AFTER)
        .map(|value| value.to_str().map_err(|_| SourceError::RetryDeadline))
        .transpose()?;
    Ok(SourceError::RateLimited {
        retry_after: retry_after(value)?,
    })
}

fn retry_after(value: Option<&str>) -> Result<Duration, SourceError> {
    let Some(value) = value else {
        return Ok(Duration::from_secs(60));
    };
    let seconds = if value.bytes().all(|byte| byte.is_ascii_digit()) && !value.is_empty() {
        value
            .parse::<u32>()
            .map(u64::from)
            .map_err(|_| SourceError::RetryDeadline)?
    } else {
        // Slack specifies delta-seconds. Other formats fail closed, causing the
        // worker to stop; they must never turn into a shorter default retry.
        return Err(SourceError::RetryDeadline);
    };
    Ok(Duration::from_secs(seconds.max(6)))
}

fn profile_image(bytes: &[u8], expected_user: &str) -> Result<Url, SourceError> {
    if bytes.len() > PROFILE_LIMIT {
        return Err(SourceError::Response);
    }
    #[derive(Deserialize)]
    struct Envelope {
        ok: bool,
        user: Option<User>,
    }
    #[derive(Deserialize)]
    struct User {
        id: String,
        profile: Profile,
    }
    #[derive(Deserialize)]
    struct Profile {
        image_72: Option<String>,
        image_48: Option<String>,
        image_192: Option<String>,
        image_32: Option<String>,
    }
    let envelope: Envelope = serde_json::from_slice(bytes).map_err(|_| SourceError::Response)?;
    let user = envelope
        .user
        .filter(|user| envelope.ok && user.id == expected_user)
        .ok_or(SourceError::Scope)?;
    [
        user.profile.image_72,
        user.profile.image_48,
        user.profile.image_192,
        user.profile.image_32,
    ]
    .into_iter()
    .flatten()
    .find_map(|value| image_url(&value).ok())
    .ok_or(SourceError::Image)
}

/// Closed host/path/query allowlist. In particular WordPress may carry only a
/// known avatar path, and Gravatar defaults cannot name arbitrary proxy targets.
pub fn image_url(value: &str) -> Result<Url, SourceError> {
    if value.len() > 2048
        || !value.bytes().all(|byte| byte.is_ascii_graphic())
        || value.contains(['\\', '#'])
    {
        return Err(SourceError::Image);
    }
    let rest = value.strip_prefix("https://").ok_or(SourceError::Image)?;
    let authority = rest.split(['/', '?']).next().ok_or(SourceError::Image)?;
    if authority.contains('@') {
        return Err(SourceError::Image);
    }
    let url = Url::parse(value).map_err(|_| SourceError::Image)?;
    let host = url.host_str().ok_or(SourceError::Image)?;
    if authority != host && authority != format!("{host}:443") {
        return Err(SourceError::Image);
    }
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || url.port().is_some_and(|port| port != 443)
        || host.parse::<std::net::IpAddr>().is_ok()
    {
        return Err(SourceError::Image);
    }
    // Reject path normalization tricks before the URL parser can erase them.
    let raw_path = rest
        .strip_prefix(authority)
        .unwrap_or_default()
        .split('?')
        .next()
        .unwrap_or_default();
    if raw_path
        .split('/')
        .any(|segment| matches!(segment, "." | ".."))
        || !raw_path
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"/._-".contains(&byte))
    {
        return Err(SourceError::Image);
    }
    let path = url.path();
    let allowed = match host {
        "avatars.slack-edge.com" => path.len() > 1,
        "a.slack-edge.com" => slack_static(path),
        host if gravatar_host(host) => gravatar_path(path),
        "i0.wp.com" | "i1.wp.com" | "i2.wp.com" => path
            .strip_prefix('/')
            .and_then(|path| path.split_once('/'))
            .is_some_and(|(origin, path)| {
                (gravatar_host(origin) && gravatar_path(&format!("/{path}")))
                    || (origin == "a.slack-edge.com" && slack_static(&format!("/{path}")))
            }),
        _ => false,
    };
    if !allowed || !allowed_query(&url) {
        return Err(SourceError::Image);
    }
    Ok(url)
}

fn gravatar_host(host: &str) -> bool {
    matches!(
        host,
        "gravatar.com"
            | "secure.gravatar.com"
            | "www.gravatar.com"
            | "0.gravatar.com"
            | "1.gravatar.com"
            | "2.gravatar.com"
    )
}

fn gravatar_path(path: &str) -> bool {
    path.strip_prefix("/avatar/").is_some_and(|hash| {
        let hash = hash.strip_suffix(".jpg").unwrap_or(hash);
        matches!(hash.len(), 32 | 64) && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
    })
}

fn slack_static(path: &str) -> bool {
    let path = if path.starts_with("/img/") {
        path
    } else {
        let Some((version, rest)) = path.strip_prefix('/').and_then(|path| path.split_once('/'))
        else {
            return false;
        };
        if !(1..=32).contains(&version.len())
            || !version.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return false;
        }
        let Some(rest) = rest.strip_prefix("img/") else {
            return false;
        };
        return static_image_name(rest);
    };
    static_image_name(path.strip_prefix("/img/").unwrap_or_default())
}

fn static_image_name(path: &str) -> bool {
    (path.starts_with("avatars/") || path.starts_with("services/"))
        && path
            .split('/')
            .all(|part| !part.is_empty() && !matches!(part, "." | ".."))
        && [".png", ".jpg", ".jpeg", ".gif", ".webp"]
            .iter()
            .any(|suffix| path.ends_with(suffix))
}

fn allowed_query(url: &Url) -> bool {
    let mut seen = std::collections::BTreeSet::new();
    url.query_pairs().all(|(key, value)| {
        seen.insert(key.to_string())
            && match key.as_ref() {
                "s" | "size" | "w" | "h" => {
                    value.parse::<u16>().is_ok_and(|n| (1..=512).contains(&n))
                }
                "r" | "rating" => matches!(value.as_ref(), "g" | "pg"),
                "f" | "forcedefault" => value == "y",
                "ssl" => value == "1",
                "d" | "default" => {
                    matches!(
                        value.as_ref(),
                        "404"
                            | "mp"
                            | "identicon"
                            | "monsterid"
                            | "wavatar"
                            | "retro"
                            | "robohash"
                            | "blank"
                    ) || value
                        .strip_prefix("https://a.slack-edge.com")
                        .is_some_and(|path| {
                            slack_static(path)
                                && path.bytes().all(|byte| {
                                    byte.is_ascii_alphanumeric() || b"/._-".contains(&byte)
                                })
                                && !path.split('/').any(|segment| matches!(segment, "." | ".."))
                        })
                }
                _ => false,
            }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closed_image_url_policy() {
        for value in [
            "https://avatars.slack-edge.com/2026-01-01/123_abc_72.jpg",
            "https://a.slack-edge.com/img/avatars/ava_0001-72.png",
            "https://a.slack-edge.com/80588/img/avatars/ava_0001-72.png",
            "https://a.slack-edge.com/df10d/img/services/app_icon_48.png",
            "https://secure.gravatar.com/avatar/0123456789abcdef0123456789abcdef?s=72&d=mp",
            "https://i2.wp.com/secure.gravatar.com/avatar/0123456789abcdef0123456789abcdef?ssl=1&s=72",
            "https://i0.wp.com/a.slack-edge.com/img/avatars/ava_0001.png",
            "https://i0.wp.com/a.slack-edge.com/80588/img/avatars/ava_0001.png",
            "https://secure.gravatar.com/avatar/0123456789abcdef0123456789abcdef?d=https%3A%2F%2Fa.slack-edge.com%2F80588%2Fimg%2Favatars%2Fava_0001.png",
        ] {
            assert!(image_url(value).is_ok(), "synthetic permitted URL rejected");
        }
        for value in [
            "http://avatars.slack-edge.com/a.png",
            "https://127.0.0.1/a.png",
            "https://[::1]/a.png",
            "https://avatars.slack-edge.com.evil.test/a.png",
            "https://user@avatars.slack-edge.com/a.png",
            "https://@avatars.slack-edge.com/a.png",
            "https://avatars.slack-edge.com:444/a.png",
            "https://avatars.slack-edge.com/a.png#x",
            "https://avatars.slack-edge.com/a/../b.png",
            "https://avatars.slack-edge.com/%2e%2e/b.png",
            "https://a.slack-edge.com/api/anything",
            "https://secure.gravatar.com/profile/test",
            "https://i3.wp.com/secure.gravatar.com/avatar/0123456789abcdef0123456789abcdef",
            "https://i0.wp.com/evil.test/image.png",
            "https://i0.wp.com/secure.gravatar.com/not-an-avatar/image.png",
            "https://secure.gravatar.com/avatar/0123456789abcdef0123456789abcdef?d=https%3A%2F%2Fevil.test%2Fa.png",
            "https://avatars.slack-edge.com/a.png?url=https://evil.test",
            "https://avatars.slack-edge.com/a.png?s=72&s=1000",
        ] {
            assert!(
                image_url(value).is_err(),
                "synthetic prohibited URL admitted"
            );
        }
    }

    #[test]
    fn gravatar_optional_jpg_direct_and_wordpress() {
        let query = "?s=72&ssl=1&d=https%3A%2F%2Fa.slack-edge.com%2F80588%2Fimg%2Favatars%2Fava_0001-72.png";
        for base in [
            "https://secure.gravatar.com/avatar/",
            "https://www.gravatar.com/avatar/",
            "https://i0.wp.com/secure.gravatar.com/avatar/",
            "https://i1.wp.com/www.gravatar.com/avatar/",
            "https://i2.wp.com/0.gravatar.com/avatar/",
        ] {
            for length in [32, 64] {
                let hash = "a".repeat(length);
                for suffix in ["", ".jpg"] {
                    assert!(
                        image_url(&format!("{base}{hash}{suffix}{query}")).is_ok(),
                        "synthetic Gravatar form rejected"
                    );
                }
                for suffix in [".JPG", ".jpeg", ".png", ".jpg.jpg", ".jpg/extra"] {
                    assert!(
                        image_url(&format!("{base}{hash}{suffix}{query}")).is_err(),
                        "synthetic unsupported Gravatar suffix admitted"
                    );
                }
            }
            for hash in [
                "a".repeat(31),
                "a".repeat(33),
                "a".repeat(63),
                "a".repeat(65),
                "g".repeat(32),
                String::new(),
            ] {
                assert!(
                    image_url(&format!("{base}{hash}.jpg{query}")).is_err(),
                    "synthetic malformed Gravatar hash admitted"
                );
            }
        }
        for value in [
            "https://i0.wp.com/evil.test/avatar/0123456789abcdef0123456789abcdef.jpg?s=72",
            "https://i0.wp.com/secure.gravatar.com/not-an-avatar/0123456789abcdef0123456789abcdef.jpg",
            "https://secure.gravatar.com/avatar/0123456789abcdef0123456789abcdef.jpg?d=https%3A%2F%2Fevil.test%2Fa.png",
        ] {
            assert!(
                image_url(value).is_err(),
                "synthetic arbitrary proxy target admitted"
            );
        }
    }

    #[test]
    fn profile_identity_priority_and_bound() {
        let body = br#"{"ok":true,"user":{"id":"U123","profile":{"image_72":"https://avatars.slack-edge.com/72.png","image_48":"https://avatars.slack-edge.com/48.png"}}}"#;
        assert_eq!(profile_image(body, "U123").unwrap().path(), "/72.png");
        assert!(matches!(
            profile_image(body, "U999"),
            Err(SourceError::Scope)
        ));
        assert!(profile_image(&vec![b' '; PROFILE_LIMIT + 1], "U123").is_err());
        assert!(profile_image(br#"{"ok":false}"#, "U123").is_err());
    }

    #[test]
    fn retry_and_token_bounds() {
        assert_eq!(
            retry_after(Some("3600")).unwrap(),
            Duration::from_secs(3600)
        );
        assert_eq!(retry_after(Some("0")).unwrap(), PROFILE_INTERVAL);
        assert_eq!(retry_after(None).unwrap(), Duration::from_secs(60));
        assert!(retry_after(Some("999999999999999999999999")).is_err());
        assert!(retry_after(Some("invalid")).is_err());
        assert!(!valid_token(b"synthetic\r\ninjected"));
        assert!(!valid_token(&vec![b'x'; 4097]));
    }
}
