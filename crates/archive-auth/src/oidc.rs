//! Pinned Slack OIDC code exchange and cryptographic ID-token verification.
use crate::{
    AuthError, CALLBACK_PATH, IdentityProvider, SLACK_AUTHORIZE_URL, SLACK_ISSUER, SLACK_JWKS_URL,
    SLACK_TOKEN_URL, VerifiedSlackIdentity, credentials::SlackOidcCredentials,
};
use async_trait::async_trait;
use openidconnect::{
    AccessToken, AccessTokenHash, AdditionalClaims, ClientId, HttpRequest, HttpResponse, IdToken,
    IdTokenVerifier, IssuerUrl, Nonce,
    core::{
        CoreGenderClaim, CoreJsonWebKeySet, CoreJweContentEncryptionAlgorithm,
        CoreJwsSigningAlgorithm,
    },
    http,
    url::Url,
};
use serde::{Deserialize, Serialize};
use std::{fmt, sync::Arc, time::Duration};
use zeroize::{Zeroize, Zeroizing};

const MAX_RESPONSE: usize = 256 * 1024;

/// Implementations must not log requests, response bodies or transport errors.
#[async_trait]
pub trait OidcHttpTransport: Send + Sync {
    async fn execute(&self, request: HttpRequest) -> Result<HttpResponse, AuthError>;
}

pub struct ReqwestOidcTransport {
    client: reqwest::Client,
}
impl ReqwestOidcTransport {
    pub fn new() -> Result<Self, AuthError> {
        Ok(Self {
            client: reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(15))
                .connect_timeout(Duration::from_secs(5))
                .build()
                .map_err(|_| AuthError::Configuration)?,
        })
    }
}

fn pinned(request: &HttpRequest) -> bool {
    (request.method() == http::Method::POST && request.uri() == SLACK_TOKEN_URL)
        || (request.method() == http::Method::GET && request.uri() == SLACK_JWKS_URL)
}

#[async_trait]
impl OidcHttpTransport for ReqwestOidcTransport {
    async fn execute(&self, request: HttpRequest) -> Result<HttpResponse, AuthError> {
        if !pinned(&request) || request.body().len() > 8192 {
            return Err(AuthError::Rejected);
        }
        let (parts, mut body) = request.into_parts();
        let mut response = self
            .client
            .request(parts.method, parts.uri.to_string())
            .headers(parts.headers)
            .body(std::mem::take(&mut body))
            .send()
            .await
            .map_err(|_| AuthError::Unavailable)?;
        if response
            .content_length()
            .is_some_and(|n| n > MAX_RESPONSE as u64)
        {
            return Err(AuthError::Capacity);
        }
        let status = response.status();
        let headers = response.headers().clone();
        let mut bytes = Zeroizing::new(Vec::new());
        while let Some(chunk) = response.chunk().await.map_err(|_| AuthError::Unavailable)? {
            if bytes.len() + chunk.len() > MAX_RESPONSE {
                return Err(AuthError::Capacity);
            }
            bytes.extend_from_slice(&chunk);
            // reqwest Bytes is shared/immutable; its underlying allocation cannot be zeroized.
        }
        let mut result = http::Response::new(std::mem::take(&mut *bytes));
        *result.status_mut() = status;
        *result.headers_mut() = headers;
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openidconnect::{
        IdTokenClaims, JsonWebKeyId, PrivateSigningKey, core::CoreRsaPrivateSigningKey,
    };
    use rsa::pkcs1::{EncodeRsaPrivateKey, LineEnding};
    use serde_json::json;
    use std::sync::Mutex;

    type Claims = IdTokenClaims<SlackClaims, CoreGenderClaim>;

    struct SyntheticTransport {
        token: Vec<u8>,
        keys: Vec<u8>,
        calls: Mutex<Vec<String>>,
    }
    #[async_trait]
    impl OidcHttpTransport for SyntheticTransport {
        async fn execute(&self, request: HttpRequest) -> Result<HttpResponse, AuthError> {
            assert!(pinned(&request));
            self.calls.lock().unwrap().push(request.uri().to_string());
            let body = if request.method() == http::Method::POST {
                &self.token
            } else {
                &self.keys
            };
            Ok(http::Response::builder()
                .status(200)
                .body(body.clone())
                .unwrap())
        }
    }

    fn credentials() -> SlackOidcCredentials {
        SlackOidcCredentials::new("100000.200000".into(), "synthetic-secret".into()).unwrap()
    }
    fn provider(token: Vec<u8>, keys: Vec<u8>) -> SlackOidcProvider {
        SlackOidcProvider::with_transport(
            credentials(),
            "https://example.invalid/auth/slack/callback",
            Arc::new(SyntheticTransport {
                token,
                keys,
                calls: Mutex::new(Vec::new()),
            }),
        )
        .unwrap()
    }
    fn claims_json() -> serde_json::Value {
        let now = chrono::Utc::now().timestamp();
        json!({"iss": SLACK_ISSUER, "aud": "100000.200000", "sub": "U123ABC",
            "exp": now + 300, "iat": now, "nonce": "synthetic-nonce",
            "https://slack.com/team_id": "T123ABC", "https://slack.com/user_id": "U123ABC"})
    }
    fn signed(value: serde_json::Value, key: &CoreRsaPrivateSigningKey) -> String {
        let claims: Claims = serde_json::from_value(value).unwrap();
        SlackIdToken::new(
            claims,
            key,
            CoreJwsSigningAlgorithm::RsaSsaPkcs1V15Sha256,
            Some(&AccessToken::new("synthetic-access".into())),
            None,
        )
        .unwrap()
        .to_string()
    }
    fn response(id_token: &str, access: &str) -> Vec<u8> {
        serde_json::to_vec(
            &json!({"id_token": id_token, "access_token": access, "token_type": "Bearer"}),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn signed_identity_and_adversarial_claims() {
        // In-memory synthetic key; never written or displayed.
        let private = rsa::RsaPrivateKey::new(&mut rand_08::rngs::OsRng, 2048).unwrap();
        let pem = private.to_pkcs1_pem(LineEnding::LF).unwrap();
        let key = CoreRsaPrivateSigningKey::from_pem(
            &pem,
            Some(JsonWebKeyId::new("synthetic-key".into())),
        )
        .unwrap();
        let keys =
            serde_json::to_vec(&CoreJsonWebKeySet::new(vec![key.as_verification_key()])).unwrap();
        let jwt = signed(claims_json(), &key);
        let good = provider(response(&jwt, "synthetic-access"), keys.clone());
        let identity = good
            .verify_code("synthetic-code", "synthetic-nonce")
            .await
            .unwrap();
        assert_eq!(identity.team_id(), "T123ABC");
        assert_eq!(identity.user_id(), "U123ABC");
        assert_eq!(format!("{good:?}"), "SlackOidcProvider([redacted])");
        assert_eq!(
            good.verify_code("synthetic-code", "wrong-nonce")
                .await
                .unwrap_err(),
            AuthError::Rejected
        );
        assert_eq!(
            provider(response(&jwt, "substituted-access"), keys.clone())
                .verify_code("synthetic-code", "synthetic-nonce")
                .await
                .unwrap_err(),
            AuthError::Rejected
        );
        for (field, value) in [
            ("aud", json!("wrong-client")),
            (
                "aud",
                json!(["100000.200000", "untrusted-additional-client"]),
            ),
            ("iss", json!("https://evil.invalid")),
            ("exp", json!(chrono::Utc::now().timestamp() - 60)),
            ("sub", json!("UOTHER")),
            ("nonce", serde_json::Value::Null),
            ("https://slack.com/team_id", serde_json::Value::Null),
            ("https://slack.com/user_id", serde_json::Value::Null),
        ] {
            let mut claims = claims_json();
            claims[field] = value;
            let bad = signed(claims, &key);
            assert_eq!(
                provider(response(&bad, "synthetic-access"), keys.clone())
                    .verify_code("synthetic-code", "synthetic-nonce")
                    .await
                    .unwrap_err(),
                AuthError::Rejected
            );
        }
        let other_algorithm = SlackIdToken::new(
            serde_json::from_value::<Claims>(claims_json()).unwrap(),
            &key,
            CoreJwsSigningAlgorithm::RsaSsaPkcs1V15Sha384,
            Some(&AccessToken::new("synthetic-access".into())),
            None,
        )
        .unwrap()
        .to_string();
        assert_eq!(
            provider(response(&other_algorithm, "synthetic-access"), keys.clone())
                .verify_code("synthetic-code", "synthetic-nonce")
                .await
                .unwrap_err(),
            AuthError::Rejected
        );
        let mut tampered = jwt.into_bytes();
        let start = tampered.iter().rposition(|b| *b == b'.').unwrap() + 1;
        tampered[start] = if tampered[start] == b'A' { b'B' } else { b'A' };
        assert_eq!(
            provider(
                response(std::str::from_utf8(&tampered).unwrap(), "synthetic-access"),
                keys
            )
            .verify_code("synthetic-code", "synthetic-nonce")
            .await
            .unwrap_err(),
            AuthError::Rejected
        );
    }

    #[tokio::test]
    async fn bounds_callback_and_authorization() {
        let good = provider(vec![], vec![]);
        let url = Url::parse(
            &good
                .authorization_url("synthetic-state", "synthetic-nonce")
                .unwrap(),
        )
        .unwrap();
        let query: std::collections::BTreeMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(query["scope"], "openid profile");
        assert_eq!(query["response_mode"], "form_post");
        assert_eq!(query["response_type"], "code");
        assert!(!query.contains_key("client_secret"));
        assert!(!query.contains_key("team"));
        assert!(!query.contains_key("prompt"));
        assert!(!query.contains_key("login_hint"));
        assert!(good.authorization_url("", "nonce").is_err());
        assert_eq!(
            good.verify_code(&"x".repeat(2049), "nonce")
                .await
                .unwrap_err(),
            AuthError::Rejected
        );
        for callback in [
            "http://example.invalid/auth/slack/callback",
            "https://u@example.invalid/auth/slack/callback",
            "https://example.invalid/wrong",
            "https://example.invalid/auth/slack/callback?x=1",
            "https://example.invalid/auth/slack/callback#x",
        ] {
            assert!(
                SlackOidcProvider::with_transport(
                    credentials(),
                    callback,
                    Arc::new(SyntheticTransport {
                        token: vec![],
                        keys: vec![],
                        calls: Mutex::new(vec![])
                    })
                )
                .is_err()
            );
        }
        assert_eq!(
            provider(vec![b'x'; MAX_RESPONSE + 1], vec![])
                .verify_code("code", "nonce")
                .await
                .unwrap_err(),
            AuthError::Capacity
        );
        let error = provider(b"raw-provider-secret-response".to_vec(), vec![])
            .verify_code("code", "nonce")
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "auth_request_rejected");
        assert_eq!(format!("{error:?}"), "Rejected");
    }

    #[test]
    fn optional_team_hint_is_validated_and_emitted_once() {
        for team in [
            "T1".to_owned(),
            "T123ABC".to_owned(),
            format!("T{}", "A".repeat(63)),
        ] {
            let hinted = provider(vec![], vec![])
                .with_team_hint(Some("TOTHER"))
                .unwrap()
                .with_team_hint(Some(&team))
                .unwrap();
            let url = Url::parse(
                &hinted
                    .authorization_url("synthetic-state", "synthetic-nonce")
                    .unwrap(),
            )
            .unwrap();
            let teams: Vec<_> = url
                .query_pairs()
                .filter(|(name, _)| name == "team")
                .map(|(_, value)| value.into_owned())
                .collect();
            assert_eq!(teams, [team]);
            assert!(!url.query_pairs().any(|(name, _)| {
                matches!(name.as_ref(), "client_secret" | "prompt" | "login_hint")
            }));
            assert_eq!(format!("{hinted:?}"), "SlackOidcProvider([redacted])");

            let unhinted = hinted.with_team_hint(None).unwrap();
            let url = Url::parse(
                &unhinted
                    .authorization_url("synthetic-state", "synthetic-nonce")
                    .unwrap(),
            )
            .unwrap();
            assert!(!url.query_pairs().any(|(name, _)| name == "team"));
        }
    }

    #[test]
    fn invalid_team_hints_are_configuration_errors() {
        for team in [
            "",
            "T",
            "U123ABC",
            "W123ABC",
            "t123ABC",
            "T123abc",
            "T_123",
            " T123",
            "T123 ",
            "T123\n",
            "T123&team=TOTHER",
            "T123%20",
            "T１２３",
        ] {
            assert!(matches!(
                provider(vec![], vec![]).with_team_hint(Some(team)),
                Err(AuthError::Configuration)
            ));
        }
        assert!(matches!(
            provider(vec![], vec![]).with_team_hint(Some(&format!("T{}", "A".repeat(64)))),
            Err(AuthError::Configuration)
        ));
    }

    struct RejectedTransport {
        status: u16,
        fail: bool,
    }

    #[async_trait]
    impl OidcHttpTransport for RejectedTransport {
        async fn execute(&self, request: HttpRequest) -> Result<HttpResponse, AuthError> {
            assert_eq!(request.uri().to_string(), SLACK_TOKEN_URL);
            if self.fail {
                return Err(AuthError::Unavailable);
            }
            Ok(http::Response::builder()
                .status(self.status)
                .header(http::header::LOCATION, "https://untrusted.invalid/")
                .body(b"synthetic-sensitive-upstream-error".to_vec())
                .unwrap())
        }
    }

    #[tokio::test]
    async fn redirects_and_transport_failures_are_not_followed_or_exposed() {
        for (status, fail) in [
            (302, false),
            (307, false),
            (429, false),
            (500, false),
            (200, true),
        ] {
            let provider = SlackOidcProvider::with_transport(
                credentials(),
                "https://example.invalid/auth/slack/callback",
                Arc::new(RejectedTransport { status, fail }),
            )
            .unwrap();
            let error = provider
                .verify_code("synthetic-code", "synthetic-nonce")
                .await
                .unwrap_err();
            assert_eq!(error, AuthError::Unavailable);
            assert_eq!(error.to_string(), "auth_provider_unavailable");
        }
    }

    #[tokio::test]
    async fn concrete_transport_rejects_unpinned_requests_without_network() {
        let transport = ReqwestOidcTransport::new().unwrap();
        for (method, uri) in [
            ("GET", SLACK_TOKEN_URL),
            ("POST", SLACK_JWKS_URL),
            ("POST", "http://slack.com/api/openid.connect.token"),
            (
                "POST",
                "https://slack.com/api/openid.connect.token?destination=other",
            ),
            ("GET", "https://untrusted.invalid/keys"),
        ] {
            let request = http::Request::builder()
                .method(method)
                .uri(uri)
                .body(Vec::new())
                .unwrap();
            assert_eq!(
                transport.execute(request).await.unwrap_err(),
                AuthError::Rejected
            );
        }
    }
}

pub struct SlackOidcProvider {
    credentials: SlackOidcCredentials,
    callback: Url,
    transport: Arc<dyn OidcHttpTransport>,
    team_hint: Option<String>,
}
impl fmt::Debug for SlackOidcProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SlackOidcProvider([redacted])")
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct SlackClaims {
    #[serde(rename = "https://slack.com/team_id")]
    team_id: Option<String>,
    #[serde(rename = "https://slack.com/user_id")]
    user_id: Option<String>,
}
impl AdditionalClaims for SlackClaims {}
type SlackIdToken = IdToken<
    SlackClaims,
    CoreGenderClaim,
    CoreJweContentEncryptionAlgorithm,
    CoreJwsSigningAlgorithm,
>;

#[derive(Deserialize)]
struct TokenDocument {
    id_token: String,
    access_token: String,
    token_type: String,
}
impl Drop for TokenDocument {
    fn drop(&mut self) {
        self.id_token.zeroize();
        self.access_token.zeroize();
    }
}

impl SlackOidcProvider {
    pub fn new(credentials: SlackOidcCredentials, callback: &str) -> Result<Self, AuthError> {
        Self::with_transport(
            credentials,
            callback,
            Arc::new(ReqwestOidcTransport::new()?),
        )
    }

    pub fn with_transport(
        credentials: SlackOidcCredentials,
        callback: &str,
        transport: Arc<dyn OidcHttpTransport>,
    ) -> Result<Self, AuthError> {
        if callback.len() > 2048 {
            return Err(AuthError::Configuration);
        }
        let url = Url::parse(callback).map_err(|_| AuthError::Configuration)?;
        if url.scheme() != "https"
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.path() != CALLBACK_PATH
            || url.query().is_some()
            || url.fragment().is_some()
            || url.as_str() != callback
        {
            return Err(AuthError::Configuration);
        }
        Ok(Self {
            credentials,
            callback: url,
            transport,
            team_hint: None,
        })
    }

    /// Optional Slack workspace selection hint, not an authorization constraint.
    /// Uses the same strict team-ID validation as verified identity claims.
    pub fn with_team_hint(mut self, team_hint: Option<&str>) -> Result<Self, AuthError> {
        if team_hint.is_some_and(|team| !slack_id(team, b'T')) {
            return Err(AuthError::Configuration);
        }
        self.team_hint = team_hint.map(str::to_owned);
        Ok(self)
    }

    async fn request(&self, request: HttpRequest) -> Result<Zeroizing<Vec<u8>>, AuthError> {
        if !pinned(&request) {
            return Err(AuthError::Rejected);
        }
        // Custom asynchronous SDK HTTP adapter; no SDK reqwest feature is needed.
        let http_client =
            |request: HttpRequest| async move { self.transport.execute(request).await };
        let response: HttpResponse = http_client(request).await?;
        let status = response.status();
        let bytes = Zeroizing::new(response.into_body());
        if bytes.len() > MAX_RESPONSE {
            return Err(AuthError::Capacity);
        }
        if !status.is_success() {
            return Err(AuthError::Unavailable);
        }
        Ok(bytes)
    }
}

fn bounded(value: &str, max: usize) -> bool {
    !value.is_empty() && value.len() <= max && value.bytes().all(|b| b.is_ascii_graphic())
}
fn slack_id(value: &str, prefix: u8) -> bool {
    value.len() >= 2
        && value.len() <= 64
        && value.as_bytes()[0] == prefix
        && value
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

#[async_trait]
impl IdentityProvider for SlackOidcProvider {
    fn authorization_url(&self, state: &str, nonce: &str) -> Result<String, AuthError> {
        if !bounded(state, 512) || !bounded(nonce, 512) {
            return Err(AuthError::Rejected);
        }
        let mut url = Url::parse(SLACK_AUTHORIZE_URL).map_err(|_| AuthError::Configuration)?;
        url.query_pairs_mut().extend_pairs([
            ("client_id", self.credentials.client_id()),
            ("redirect_uri", self.callback.as_str()),
            ("scope", "openid profile"),
            ("response_type", "code"),
            ("response_mode", "form_post"),
            ("state", state),
            ("nonce", nonce),
        ]);
        if let Some(team) = &self.team_hint {
            url.query_pairs_mut().append_pair("team", team);
        }
        Ok(url.into())
    }

    async fn verify_code(
        &self,
        code: &str,
        nonce: &str,
    ) -> Result<VerifiedSlackIdentity, AuthError> {
        if !bounded(code, 2048) || !bounded(nonce, 512) {
            return Err(AuthError::Rejected);
        }
        let form = Zeroizing::new(
            openidconnect::url::form_urlencoded::Serializer::new(String::new())
                .extend_pairs([
                    ("grant_type", "authorization_code"),
                    ("code", code),
                    ("client_id", self.credentials.client_id()),
                    ("client_secret", self.credentials.client_secret()),
                    ("redirect_uri", self.callback.as_str()),
                ])
                .finish(),
        );
        let request = http::Request::builder()
            .method("POST")
            .uri(SLACK_TOKEN_URL)
            .header(
                http::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(form.as_bytes().to_vec())
            .map_err(|_| AuthError::Configuration)?;
        let token_bytes = self.request(request).await?;
        let token: TokenDocument =
            serde_json::from_slice(&token_bytes).map_err(|_| AuthError::Rejected)?;
        if !bounded(&token.id_token, MAX_RESPONSE)
            || !bounded(&token.access_token, 8192)
            || !token.token_type.eq_ignore_ascii_case("bearer")
        {
            return Err(AuthError::Rejected);
        }
        let keys_bytes = self
            .request(
                http::Request::builder()
                    .method("GET")
                    .uri(SLACK_JWKS_URL)
                    .body(Vec::new())
                    .map_err(|_| AuthError::Configuration)?,
            )
            .await?;
        let keys: CoreJsonWebKeySet =
            serde_json::from_slice(&keys_bytes).map_err(|_| AuthError::Rejected)?;
        let verifier = IdTokenVerifier::new_public_client(
            ClientId::new(self.credentials.client_id().into()),
            IssuerUrl::new(SLACK_ISSUER.into()).map_err(|_| AuthError::Configuration)?,
            keys,
        )
        .set_allowed_algs([CoreJwsSigningAlgorithm::RsaSsaPkcs1V15Sha256]);
        let id_token: SlackIdToken = token.id_token.parse().map_err(|_| AuthError::Rejected)?;
        let claims = id_token
            .claims(&verifier, &Nonce::new(nonce.into()))
            .map_err(|_| AuthError::Rejected)?;
        if let Some(expected) = claims.access_token_hash() {
            let actual = AccessTokenHash::from_token(
                &AccessToken::new(token.access_token.clone()),
                id_token.signing_alg().map_err(|_| AuthError::Rejected)?,
                id_token
                    .signing_key(&verifier)
                    .map_err(|_| AuthError::Rejected)?,
            )
            .map_err(|_| AuthError::Rejected)?;
            if &actual != expected {
                return Err(AuthError::Rejected);
            }
        }
        let extra = claims.additional_claims();
        let team = extra.team_id.as_deref().ok_or(AuthError::Rejected)?;
        let user = extra.user_id.as_deref().ok_or(AuthError::Rejected)?;
        if !slack_id(team, b'T')
            || !(slack_id(user, b'U') || slack_id(user, b'W'))
            || claims.subject().as_str() != user
        {
            return Err(AuthError::Rejected);
        }
        Ok(VerifiedSlackIdentity {
            team_id: team.into(),
            user_id: user.into(),
        })
    }
}
