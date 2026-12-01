//! In-memory composition tests: real OIDC verification, login service and router.
//! No sockets, real credentials, browser cookie engine or archive/DB authorization.
#![cfg(test)]

use crate::{
    AuthError, CALLBACK_PATH, SLACK_AUTHORIZE_URL, SLACK_ISSUER, SLACK_JWKS_URL, SLACK_TOKEN_URL,
    credentials::SlackOidcCredentials,
    login::{LoginConfig, LoginService},
    oidc::{OidcHttpTransport, SlackOidcProvider},
    web,
};
use async_trait::async_trait;
use axum::{
    Router,
    body::{Body, to_bytes},
    extract::Request,
    http::{HeaderMap, HeaderValue, header},
    response::Response,
};
use openidconnect::{
    AccessToken, AdditionalClaims, HttpRequest, HttpResponse, IdToken, IdTokenClaims, JsonWebKeyId,
    PrivateSigningKey,
    core::{
        CoreGenderClaim, CoreJsonWebKeySet, CoreJweContentEncryptionAlgorithm,
        CoreJwsSigningAlgorithm, CoreRsaPrivateSigningKey,
    },
    http,
    url::{Url, form_urlencoded},
};
use rsa::pkcs1::{EncodeRsaPrivateKey, LineEnding};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};
use tower::ServiceExt;

const PUBLIC: &str = "https://slacklogger.team-logbook.workers.dev";
const CLIENT: &str = "100000.200000";
const SECRET: &str = "synthetic-only-secret";
const CODE: &str = "synthetic-code+&=encoded";
const ACCESS: &str = "synthetic-only-access";

// Suppress underlying error Debug output; never print cookies, JWTs or key PEM.
fn checked<T, E>(result: Result<T, E>) -> T {
    result.ok().expect("synthetic flow operation failed")
}
fn form(pairs: &[(&str, &str)]) -> String {
    form_urlencoded::Serializer::new(String::new())
        .extend_pairs(pairs.iter().copied())
        .finish()
}

struct Transport {
    token: Mutex<Option<Vec<u8>>>,
    keys: Vec<u8>,
    exchanges: AtomicUsize,
    key_fetches: AtomicUsize,
}
#[async_trait]
impl OidcHttpTransport for Transport {
    async fn execute(&self, request: HttpRequest) -> Result<HttpResponse, AuthError> {
        let bytes = if request.method() == http::Method::POST && request.uri() == SLACK_TOKEN_URL {
            let redirect = format!("{PUBLIC}{CALLBACK_PATH}");
            let expected = form(&[
                ("grant_type", "authorization_code"),
                ("code", CODE),
                ("client_id", CLIENT),
                ("client_secret", SECRET),
                ("redirect_uri", &redirect),
            ]);
            assert!(
                request.body().as_slice() == expected.as_bytes(),
                "token exchange form mismatch"
            );
            assert!(
                request
                    .headers()
                    .get(header::CONTENT_TYPE)
                    .is_some_and(|v| v == "application/x-www-form-urlencoded"),
                "token content type mismatch"
            );
            self.exchanges.fetch_add(1, Ordering::SeqCst);
            checked(self.token.lock())
                .take()
                .expect("synthetic token response missing")
        } else if request.method() == http::Method::GET && request.uri() == SLACK_JWKS_URL {
            assert!(request.body().is_empty(), "unexpected JWKS request body");
            self.key_fetches.fetch_add(1, Ordering::SeqCst);
            self.keys.clone()
        } else {
            panic!("unexpected OIDC transport endpoint or method");
        };
        Ok(checked(
            http::Response::builder()
                .status(200)
                .header(header::CONTENT_TYPE, "application/json")
                .body(bytes),
        ))
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct SyntheticClaims {
    #[serde(rename = "https://slack.com/team_id")]
    team: String,
    #[serde(rename = "https://slack.com/user_id")]
    user: String,
}
impl AdditionalClaims for SyntheticClaims {}
type SignedToken = IdToken<
    SyntheticClaims,
    CoreGenderClaim,
    CoreJweContentEncryptionAlgorithm,
    CoreJwsSigningAlgorithm,
>;

struct Fixture {
    app: Router,
    service: Arc<LoginService>,
    transport: Arc<Transport>,
    key: CoreRsaPrivateSigningKey,
}
struct Flow {
    state: String,
    nonce: String,
    browser: String,
}

impl Fixture {
    fn new() -> Self {
        let private = checked(rsa::RsaPrivateKey::new(&mut rand_08::rngs::OsRng, 2048));
        // CoreRsaPrivateSigningKey expects PKCS#1, not PKCS#8.
        let pem = checked(private.to_pkcs1_pem(LineEnding::LF));
        let key = checked(CoreRsaPrivateSigningKey::from_pem(
            &pem,
            Some(JsonWebKeyId::new("synthetic-flow-key".into())),
        ));
        let transport = Arc::new(Transport {
            token: Mutex::new(None),
            keys: checked(serde_json::to_vec(&CoreJsonWebKeySet::new(vec![
                key.as_verification_key(),
            ]))),
            exchanges: AtomicUsize::new(0),
            key_fetches: AtomicUsize::new(0),
        });
        let credentials = checked(SlackOidcCredentials::new(CLIENT.into(), SECRET.into()));
        let provider = checked(SlackOidcProvider::with_transport(
            credentials,
            &format!("{PUBLIC}{CALLBACK_PATH}"),
            transport.clone(),
        ));
        let service = Arc::new(checked(LoginService::new(
            Arc::new(provider),
            LoginConfig {
                allowed_identities: [("TSYNTHETIC".into(), "USYNTHETIC".into())].into(),
                ..LoginConfig::default()
            },
        )));
        Self {
            app: checked(web::router(service.clone(), PUBLIC)),
            service,
            transport,
            key,
        }
    }

    async fn send(&self, request: Request, status: u16) -> Response {
        let response = checked(self.app.clone().oneshot(request).await);
        assert!(
            response.status().as_u16() == status,
            "unexpected synthetic HTTP status"
        );
        assert!(response.headers()[header::CACHE_CONTROL] == "no-store");
        response
    }

    async fn begin(&self) -> Flow {
        let response = self.send(post("/auth/slack/start", "", None), 303).await;
        let mut url = checked(Url::parse(checked(
            response.headers()[header::LOCATION].to_str(),
        )));
        let query: BTreeMap<_, _> = url.query_pairs().into_owned().collect();
        assert!(query.get("client_id").is_some_and(|v| v == CLIENT));
        assert!(
            query
                .get("redirect_uri")
                .is_some_and(|v| v == &format!("{PUBLIC}{CALLBACK_PATH}"))
        );
        assert!(query.get("response_mode").is_some_and(|v| v == "form_post"));
        url.set_query(None);
        assert!(
            url.as_str() == SLACK_AUTHORIZE_URL,
            "authorization endpoint mismatch"
        );
        Flow {
            state: query.get("state").expect("state missing").clone(),
            nonce: query.get("nonce").expect("nonce missing").clone(),
            browser: cookie(&response, web::BROWSER_COOKIE),
        }
    }

    fn prepare_token(&self, flow: &Flow, fault: &str) {
        let now = chrono::Utc::now().timestamp();
        let claims: IdTokenClaims<SyntheticClaims, CoreGenderClaim> = checked(
            serde_json::from_value(json!({
                "iss": SLACK_ISSUER, "aud": CLIENT, "sub": "USYNTHETIC", "exp": now + 300, "iat": now,
                "nonce": if fault == "nonce" { "wrong-synthetic-nonce" } else { &flow.nonce },
                "https://slack.com/team_id": "TSYNTHETIC", "https://slack.com/user_id": "USYNTHETIC"
            })),
        );
        // The signing constructor calculates a genuine at_hash from this access token.
        let mut jwt = checked(SignedToken::new(
            claims,
            &self.key,
            CoreJwsSigningAlgorithm::RsaSsaPkcs1V15Sha256,
            Some(&AccessToken::new(ACCESS.into())),
            None,
        ))
        .to_string();
        if fault == "signature" {
            let mut bytes = jwt.into_bytes();
            let index = bytes
                .iter()
                .rposition(|b| *b == b'.')
                .expect("JWT structure missing")
                + 1;
            bytes[index] = if bytes[index] == b'A' { b'B' } else { b'A' };
            jwt = checked(String::from_utf8(bytes));
        }
        let access = if fault == "at_hash" {
            "substituted-synthetic-access"
        } else {
            ACCESS
        };
        *checked(self.transport.token.lock()) = Some(checked(serde_json::to_vec(&json!({
            "id_token": jwt, "access_token": access, "token_type": "Bearer"
        }))));
    }
}

fn post(path: &str, body: &str, cookies: Option<&str>) -> Request {
    let callback = path == CALLBACK_PATH;
    let mut builder = Request::builder()
        .method("POST")
        .uri(path)
        .header(header::ORIGIN, if callback { SLACK_ISSUER } else { PUBLIC })
        .header(
            "sec-fetch-site",
            if callback {
                "cross-site"
            } else {
                "same-origin"
            },
        );
    if callback {
        builder = builder.header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    }
    if let Some(cookies) = cookies {
        builder = builder.header(header::COOKIE, cookies);
    }
    checked(builder.body(Body::from(body.to_owned())))
}
fn cookie(response: &Response, name: &str) -> String {
    let prefix = format!("{name}=");
    let value = response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|v| checked(v.to_str()))
        .find(|v| v.starts_with(&prefix))
        .expect("expected cookie missing");
    assert!(
        value.contains("; Secure; HttpOnly; Path=/; SameSite=Lax;"),
        "cookie flags missing"
    );
    value
        .split(';')
        .next()
        .expect("cookie pair missing")
        .to_owned()
}

#[tokio::test]
async fn signed_oidc_form_post_browser_binding_session_and_logout() {
    let fixture = Fixture::new();
    let flow = fixture.begin().await;
    fixture.prepare_token(&flow, "none");
    let body = form(&[("state", &flow.state), ("code", CODE)]);
    let callback = fixture.send(post(CALLBACK_PATH, &body, None), 303).await;
    assert!(callback.headers()[header::LOCATION] == "/auth/slack/finish");
    assert!(
        callback
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .count()
            == 1,
        "callback must issue only transient state, never browser proof or session"
    );
    let state_cookie = cookie(&callback, web::STATE_COOKIE);
    let finish = fixture
        .send(
            checked(
                Request::builder()
                    .uri("/auth/slack/finish")
                    .body(Body::empty()),
            ),
            200,
        )
        .await;
    let html = checked(String::from_utf8(
        checked(to_bytes(finish.into_body(), 4096).await).to_vec(),
    ));
    assert!(
        !html.contains(&flow.state) && !html.contains(&flow.nonce),
        "finish leaked transaction data"
    );
    let denied = fixture
        .send(post("/auth/slack/complete", "", Some(&state_cookie)), 400)
        .await;
    assert!(
        !denied.headers().contains_key(header::SET_COOKIE),
        "missing browser issued cookie"
    );
    let complete = fixture
        .send(
            post(
                "/auth/slack/complete",
                "",
                Some(&format!("{}; {state_cookie}", flow.browser)),
            ),
            204,
        )
        .await;
    let session = cookie(&complete, web::SESSION_COOKIE);
    assert!(cookie(&complete, web::BROWSER_COOKIE) == format!("{}=", web::BROWSER_COOKIE));
    assert!(cookie(&complete, web::STATE_COOKIE) == format!("{}=", web::STATE_COOKIE));
    assert!(
        checked(to_bytes(complete.into_body(), 4096).await).is_empty(),
        "session body not empty"
    );
    let mut headers = HeaderMap::new();
    headers.insert(header::COOKIE, checked(HeaderValue::from_str(&session)));
    let identity = checked(web::authenticate(&fixture.service, &headers));
    assert!(identity.team_id() == "TSYNTHETIC" && identity.user_id() == "USYNTHETIC");
    fixture
        .send(post("/auth/slack/logout", "", Some(&session)), 204)
        .await;
    assert!(matches!(
        web::authenticate(&fixture.service, &headers),
        Err(AuthError::Rejected)
    ));
    assert!(fixture.transport.exchanges.load(Ordering::SeqCst) == 1);
    assert!(fixture.transport.key_fetches.load(Ordering::SeqCst) == 1);
}

#[tokio::test]
async fn real_verifier_rejects_wrong_nonce_tampered_signature_and_access_hash() {
    let fixture = Fixture::new();
    for fault in ["nonce", "signature", "at_hash"] {
        let flow = fixture.begin().await;
        fixture.prepare_token(&flow, fault);
        let body = form(&[("state", &flow.state), ("code", CODE)]);
        let rejected = fixture.send(post(CALLBACK_PATH, &body, None), 400).await;
        assert!(
            !rejected.headers().contains_key(header::SET_COOKIE),
            "failed verification issued cookie"
        );
        assert!(
            !rejected.headers().contains_key(header::LOCATION),
            "failed verification redirected"
        );
        let bytes = checked(to_bytes(rejected.into_body(), 4096).await);
        assert!(
            bytes.as_ref() == b"{\"error\":\"auth_request_rejected\"}",
            "error was not fixed"
        );
        // Supplying even the correct original proof cannot complete a rejected token.
        let cookies = format!("{}; {}={}", flow.browser, web::STATE_COOKIE, flow.state);
        let denied = fixture
            .send(post("/auth/slack/complete", "", Some(&cookies)), 400)
            .await;
        assert!(!denied.headers().contains_key(header::SET_COOKIE));
    }
    assert!(fixture.transport.exchanges.load(Ordering::SeqCst) == 3);
    assert!(fixture.transport.key_fetches.load(Ordering::SeqCst) == 3);
}
