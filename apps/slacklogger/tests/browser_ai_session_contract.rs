//! HTTP boundary tests for extended (AI client) session issuance. Closed lazy
//! pools guarantee no database connection; storage is a synthetic stub. The
//! relational rules (browser-login caller, admission, revocation) are in the
//! PostgreSQL acceptance suite.

use std::{
    collections::{BTreeSet, VecDeque},
    sync::{Arc, Mutex},
    time::Duration,
};

use archive_adapters::PgStore;
use archive_auth::{
    AuthError, VerifiedSlackIdentity,
    session::{
        BrowserSessionPrincipal, BrowserSessionStore, IssuedBrowserSession, IssuedExtendedSession,
        new_session_secret, session_digest,
    },
    web::SESSION_COOKIE,
};
use async_trait::async_trait;
use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
    response::Response,
};
use http_body_util::BodyExt;
use slacklogger::api::{AiSessionConfig, browser_router, browser_router_with_ai_sessions};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

const ORIGIN: &str = "https://archive.example.test";
const CALLER: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const EXPIRES: &str = "2027-02-06T08:00:00Z";
const TTL: Duration = Duration::from_secs(30 * 86_400);
const PATH: &str = "/api/v1/me/ai-session";

#[derive(Default)]
struct Sessions {
    results: Mutex<VecDeque<Result<(), AuthError>>>,
    extended: Mutex<Vec<([u8; 32], Duration)>>,
    authentications: Mutex<usize>,
    secrets: Mutex<Vec<String>>,
}

impl Sessions {
    fn new(results: impl IntoIterator<Item = Result<(), AuthError>>) -> Arc<Self> {
        Arc::new(Self {
            results: Mutex::new(results.into_iter().collect()),
            ..Self::default()
        })
    }

    fn extended_calls(&self) -> Vec<([u8; 32], Duration)> {
        self.extended.lock().unwrap().clone()
    }

    fn authentications(&self) -> usize {
        *self.authentications.lock().unwrap()
    }
}

#[async_trait]
impl BrowserSessionStore for Sessions {
    async fn issue(
        &self,
        _identity: &VerifiedSlackIdentity,
        _ttl: Duration,
    ) -> Result<IssuedBrowserSession, AuthError> {
        panic!("archive routes must not issue browser sessions")
    }

    async fn authenticate(&self, digest: &[u8; 32]) -> Result<BrowserSessionPrincipal, AuthError> {
        assert_eq!(digest, &session_digest(CALLER).unwrap());
        *self.authentications.lock().unwrap() += 1;
        Ok(principal())
    }

    async fn logout(&self, _digest: &[u8; 32]) -> Result<(), AuthError> {
        panic!("issuance must not log out")
    }

    async fn issue_extended(
        &self,
        caller: &[u8; 32],
        ttl: Duration,
    ) -> Result<IssuedExtendedSession, AuthError> {
        self.extended.lock().unwrap().push((*caller, ttl));
        self.results
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected issuance")?;
        let secret = new_session_secret();
        self.secrets.lock().unwrap().push(secret.to_string());
        IssuedExtendedSession::new(secret, EXPIRES.to_owned())
    }
}

fn principal() -> BrowserSessionPrincipal {
    BrowserSessionPrincipal {
        principal_id: Uuid::from_u128(7001),
        workspace_id: Uuid::from_u128(7002),
        identity_link_id: Uuid::from_u128(7003),
    }
}

async fn store() -> PgStore {
    let pool = PgPool::connect_lazy("postgres://synthetic:synthetic@127.0.0.1:1/ai_session_unused")
        .unwrap();
    pool.close().await;
    PgStore::new(pool, vec![7; 32]).unwrap()
}

fn config(principals: impl IntoIterator<Item = Uuid>) -> AiSessionConfig {
    AiSessionConfig {
        ttl: TTL,
        principals: principals.into_iter().collect::<BTreeSet<_>>(),
    }
}

async fn app(sessions: Arc<Sessions>, ai: Option<AiSessionConfig>) -> Router {
    browser_router_with_ai_sessions(store().await, sessions, ORIGIN, ai).unwrap()
}

fn post(origin: Option<&str>) -> Request<Body> {
    let mut builder = Request::builder()
        .method("POST")
        .uri(PATH)
        .header(header::COOKIE, format!("{SESSION_COOKIE}={CALLER}"));
    if let Some(origin) = origin {
        builder = builder
            .header(header::ORIGIN, origin)
            .header("sec-fetch-site", "same-origin");
    }
    builder.body(Body::empty()).unwrap()
}

async fn body(response: Response) -> (StatusCode, axum::http::HeaderMap, String) {
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, headers, String::from_utf8(bytes.to_vec()).unwrap())
}

#[tokio::test]
async fn route_is_absent_unless_configured() {
    let sessions = Sessions::new([]);
    let response = browser_router(store().await, sessions.clone(), ORIGIN)
        .unwrap()
        .oneshot(post(Some(ORIGIN)))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert!(sessions.extended_calls().is_empty());
}

#[tokio::test]
async fn listed_principal_receives_one_extended_session() {
    let sessions = Sessions::new([Ok(())]);
    let response = app(sessions.clone(), Some(config([principal().principal_id])))
        .await
        .oneshot(post(Some(ORIGIN)))
        .await
        .unwrap();
    let (status, headers, text) = body(response).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert!(headers.contains_key("x-request-id"));
    assert!(!headers.contains_key(header::SET_COOKIE));
    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
    let issued = sessions.secrets.lock().unwrap().clone();
    assert_eq!(issued.len(), 1);
    assert_eq!(value["cookie"], SESSION_COOKIE);
    assert_eq!(value["session"], issued[0]);
    assert_eq!(value["expires_at"], EXPIRES);
    assert_eq!(value.as_object().unwrap().len(), 3);
    assert!(!text.contains(CALLER));
    assert_eq!(
        sessions.extended_calls(),
        vec![(session_digest(CALLER).unwrap(), TTL)]
    );
}

#[tokio::test]
async fn unlisted_principal_is_forbidden_before_storage() {
    let sessions = Sessions::new([]);
    let response = app(sessions.clone(), Some(config([Uuid::from_u128(9999)])))
        .await
        .oneshot(post(Some(ORIGIN)))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(sessions.extended_calls().is_empty());
}

#[tokio::test]
async fn storage_refusals_map_to_fixed_errors_without_secrets() {
    for (result, expected) in [
        (Err(AuthError::Rejected), StatusCode::FORBIDDEN),
        (Err(AuthError::Capacity), StatusCode::TOO_MANY_REQUESTS),
        (Err(AuthError::Unavailable), StatusCode::SERVICE_UNAVAILABLE),
        (
            Err(AuthError::Configuration),
            StatusCode::SERVICE_UNAVAILABLE,
        ),
    ] {
        let sessions = Sessions::new([result]);
        let response = app(sessions.clone(), Some(config([principal().principal_id])))
            .await
            .oneshot(post(Some(ORIGIN)))
            .await
            .unwrap();
        let (status, headers, text) = body(response).await;
        assert_eq!(status, expected);
        assert_eq!(headers[header::CACHE_CONTROL], "no-store");
        assert!(!text.contains(CALLER));
        assert!(!text.contains("session\""));
        assert_eq!(sessions.extended_calls().len(), 1);
    }
}

#[tokio::test]
async fn cross_site_bearer_and_wrong_method_never_issue() {
    for origin in [None, Some("https://evil.example.test")] {
        let sessions = Sessions::new([]);
        let response = app(sessions.clone(), Some(config([principal().principal_id])))
            .await
            .oneshot(post(origin))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(sessions.authentications(), 0);
        assert!(sessions.extended_calls().is_empty());
    }
    let sessions = Sessions::new([]);
    let mut request = post(Some(ORIGIN));
    request.headers_mut().insert(
        header::AUTHORIZATION,
        format!("Bearer {CALLER}").parse().unwrap(),
    );
    let response = app(sessions.clone(), Some(config([principal().principal_id])))
        .await
        .oneshot(request)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert!(sessions.extended_calls().is_empty());
    let sessions = Sessions::new([]);
    let request = Request::builder()
        .method("GET")
        .uri(PATH)
        .header(header::COOKIE, format!("{SESSION_COOKIE}={CALLER}"))
        .body(Body::empty())
        .unwrap();
    let response = app(sessions.clone(), Some(config([principal().principal_id])))
        .await
        .oneshot(request)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert!(sessions.extended_calls().is_empty());
}
