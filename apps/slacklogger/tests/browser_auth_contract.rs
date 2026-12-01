//! HTTP boundary tests only. Closed lazy pools guarantee no database connection;
//! relational authorization and successful data responses need the DB suite.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};

use archive_adapters::PgStore;
use archive_auth::{
    AuthError, VerifiedSlackIdentity,
    session::{BrowserSessionPrincipal, BrowserSessionStore, IssuedBrowserSession, session_digest},
    web::SESSION_COOKIE,
};
use async_trait::async_trait;
use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
    response::Response,
    routing::get,
};
use http_body_util::BodyExt;
use slacklogger::api::browser_router;
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

const ORIGIN: &str = "https://archive.example.test";
const SECRET: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

struct Sessions {
    results: Mutex<VecDeque<Result<BrowserSessionPrincipal, AuthError>>>,
    digests: Mutex<Vec<[u8; 32]>>,
}

impl Sessions {
    fn new(
        results: impl IntoIterator<Item = Result<BrowserSessionPrincipal, AuthError>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            results: Mutex::new(results.into_iter().collect()),
            digests: Mutex::new(Vec::new()),
        })
    }

    fn calls(&self) -> usize {
        self.digests.lock().unwrap().len()
    }
}

#[async_trait]
impl BrowserSessionStore for Sessions {
    async fn issue(
        &self,
        _identity: &VerifiedSlackIdentity,
        _ttl: Duration,
    ) -> Result<IssuedBrowserSession, AuthError> {
        panic!("archive routes must not issue sessions")
    }

    async fn authenticate(&self, digest: &[u8; 32]) -> Result<BrowserSessionPrincipal, AuthError> {
        self.digests.lock().unwrap().push(*digest);
        self.results
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected session lookup")
    }

    async fn logout(&self, _digest: &[u8; 32]) -> Result<(), AuthError> {
        panic!("archive routes must not mutate sessions")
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
    let pool =
        PgPool::connect_lazy("postgres://synthetic:synthetic@127.0.0.1:1/browser_contract_unused")
            .unwrap();
    pool.close().await;
    PgStore::new(pool, vec![7; 32]).unwrap()
}

async fn app(sessions: Arc<Sessions>) -> Router {
    browser_router(store().await, sessions, ORIGIN).unwrap()
}

fn cookie() -> String {
    format!("{SESSION_COOKIE}={SECRET}")
}

fn request(path: &str) -> axum::http::request::Builder {
    Request::builder()
        .uri(path)
        .header(header::COOKIE, cookie())
}

async fn error(response: Response, expected: StatusCode) -> serde_json::Value {
    assert_eq!(response.status(), expected);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    assert!(
        response
            .headers()
            .keys()
            .all(|name| !name.as_str().starts_with("access-control-"))
    );
    let request_id = response.headers()["x-request-id"]
        .to_str()
        .unwrap()
        .to_owned();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let text = std::str::from_utf8(&bytes).unwrap();
    assert!(!text.contains(SECRET));
    assert!(!text.contains("synthetic"));
    let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(value["error"]["request_id"], request_id);
    value
}

#[tokio::test]
async fn malformed_missing_and_duplicate_cookies_never_reach_storage() {
    let sessions = Sessions::new([]);
    let app = app(sessions.clone()).await;
    let cases = [
        None,
        Some(format!("{SESSION_COOKIE}=short")),
        Some(format!("{SESSION_COOKIE}={}", "A".repeat(64))),
        Some(format!("{}; {}", cookie(), cookie())),
        Some(format!("{}; malformed", cookie())),
        Some(format!("unrelated={}; {}", "x".repeat(8192), cookie())),
    ];
    for cookie in cases {
        let mut req = Request::builder().uri("/api/v1/me");
        if let Some(cookie) = cookie {
            req = req.header(header::COOKIE, cookie);
        }
        let response = app
            .clone()
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap();
        error(response, StatusCode::UNAUTHORIZED).await;
    }
    let response = app
        .oneshot(
            request("/api/v1/me")
                .header(header::COOKIE, cookie())
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    error(response, StatusCode::UNAUTHORIZED).await;
    assert_eq!(sessions.calls(), 0);
}

#[tokio::test]
async fn authorization_and_proxy_identity_cannot_authenticate_browser_api() {
    let sessions = Sessions::new([]);
    let app = app(sessions.clone()).await;
    for with_cookie in [false, true] {
        let mut req = Request::builder()
            .uri("/api/v1/me")
            .header(header::AUTHORIZATION, "Bearer legacy-owner-token")
            .header("x-user-id", principal().principal_id.to_string())
            .header("x-forwarded-user", principal().principal_id.to_string());
        if with_cookie {
            req = req.header(header::COOKIE, cookie());
        }
        error(
            app.clone()
                .oneshot(req.body(Body::empty()).unwrap())
                .await
                .unwrap(),
            StatusCode::UNAUTHORIZED,
        )
        .await;
    }
    let req = Request::builder()
        .uri("/api/v1/me")
        .header("x-user-id", principal().principal_id.to_string())
        .header("x-forwarded-user", principal().principal_id.to_string())
        .header("x-auth-request-user", principal().principal_id.to_string())
        .body(Body::empty())
        .unwrap();
    error(app.oneshot(req).await.unwrap(), StatusCode::UNAUTHORIZED).await;
    assert_eq!(sessions.calls(), 0);
}

#[tokio::test]
async fn storage_rejection_and_outage_are_safe_and_closed() {
    for (failure, status) in [
        (AuthError::Rejected, StatusCode::UNAUTHORIZED),
        (AuthError::Unavailable, StatusCode::SERVICE_UNAVAILABLE),
        (AuthError::Configuration, StatusCode::SERVICE_UNAVAILABLE),
        (AuthError::Capacity, StatusCode::TOO_MANY_REQUESTS),
    ] {
        let sessions = Sessions::new([Err(failure)]);
        let response = app(sessions.clone())
            .await
            .oneshot(request("/api/v1/me").body(Body::empty()).unwrap())
            .await
            .unwrap();
        error(response, status).await;
        assert_eq!(sessions.calls(), 1);
        assert_eq!(
            *sessions.digests.lock().unwrap(),
            vec![session_digest(SECRET).unwrap()]
        );
    }
}

#[tokio::test]
async fn search_requires_one_exact_origin_and_same_origin_fetch_metadata() {
    let sessions = Sessions::new([]);
    let app = app(sessions.clone()).await;
    let path = format!("/api/v1/workspaces/{}/search", principal().workspace_id);
    for origin in [
        None,
        Some("null"),
        Some("https://other.example.test"),
        Some("https://archive.example.test/"),
    ] {
        let mut req = request(&path).method("POST");
        if let Some(origin) = origin {
            req = req.header(header::ORIGIN, origin);
        }
        error(
            app.clone()
                .oneshot(req.body(Body::from("{}")).unwrap())
                .await
                .unwrap(),
            StatusCode::FORBIDDEN,
        )
        .await;
    }
    for req in [
        request(&path)
            .method("POST")
            .header(header::ORIGIN, ORIGIN)
            .header(header::ORIGIN, ORIGIN),
        request(&path)
            .method("POST")
            .header(header::ORIGIN, ORIGIN)
            .header("sec-fetch-site", "same-site"),
        request(&path)
            .method("POST")
            .header(header::ORIGIN, ORIGIN)
            .header("sec-fetch-site", "cross-site"),
        request(&path)
            .method("POST")
            .header(header::ORIGIN, ORIGIN)
            .header("sec-fetch-site", "same-origin")
            .header("sec-fetch-site", "same-origin"),
    ] {
        error(
            app.clone()
                .oneshot(req.body(Body::empty()).unwrap())
                .await
                .unwrap(),
            StatusCode::FORBIDDEN,
        )
        .await;
    }
    assert_eq!(sessions.calls(), 0);
}

#[tokio::test]
async fn all_workspace_routes_reject_other_workspaces_before_database_access() {
    let other = Uuid::from_u128(8001);
    let resource = Uuid::from_u128(8002);
    for (method, suffix) in [
        ("GET", "channels".to_owned()),
        ("GET", format!("channels/{resource}/messages")),
        ("GET", format!("messages/{resource}")),
        ("GET", format!("messages/{resource}/thread")),
        ("POST", "search".to_owned()),
        ("GET", "status".to_owned()),
    ] {
        let sessions = Sessions::new([Ok(principal()), Ok(principal())]);
        let response = app(sessions.clone())
            .await
            .oneshot(
                request(&format!("/api/v1/workspaces/{other}/{suffix}"))
                    .method(method)
                    .header(header::ORIGIN, ORIGIN)
                    .header(header::CONTENT_TYPE, "application/json")
                    .header("x-workspace-id", other.to_string())
                    .body(Body::from(r#"{"query":"synthetic"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        let value = error(response, StatusCode::NOT_FOUND).await;
        assert_eq!(value["error"]["code"], "resource_not_found");
        assert_eq!(sessions.calls(), 2);
    }
}

#[tokio::test]
async fn final_check_uses_same_digest_and_rejects_logout_or_changed_binding() {
    let original = principal();
    let mut changed_principal = original;
    changed_principal.principal_id = Uuid::from_u128(9001);
    let mut changed_workspace = original;
    changed_workspace.workspace_id = Uuid::from_u128(9002);
    let mut changed_link = original;
    changed_link.identity_link_id = Uuid::from_u128(9003);
    for (result, status) in [
        (Err(AuthError::Rejected), StatusCode::UNAUTHORIZED),
        (Ok(changed_principal), StatusCode::UNAUTHORIZED),
        (Ok(changed_workspace), StatusCode::UNAUTHORIZED),
        (Ok(changed_link), StatusCode::UNAUTHORIZED),
        (Err(AuthError::Unavailable), StatusCode::SERVICE_UNAVAILABLE),
    ] {
        let sessions = Sessions::new([Ok(original), result]);
        // The missing route itself returns 404. Revalidation must replace it.
        let response = app(sessions.clone())
            .await
            .oneshot(request("/api/v1/unknown").body(Body::empty()).unwrap())
            .await
            .unwrap();
        error(response, status).await;
        assert_eq!(
            *sessions.digests.lock().unwrap(),
            vec![session_digest(SECRET).unwrap(); 2]
        );
    }
}

#[tokio::test]
async fn account_avatar_requires_cookie_and_rechecks_after_query_rejection() {
    let sessions = Sessions::new([]);
    let app = app(sessions.clone()).await;
    for authorization in [None, Some("Bearer legacy-only")] {
        let mut req = Request::builder().uri("/api/v1/me/avatar");
        if let Some(authorization) = authorization {
            req = req.header(header::AUTHORIZATION, authorization);
        }
        error(
            app.clone()
                .oneshot(req.body(Body::empty()).unwrap())
                .await
                .unwrap(),
            StatusCode::UNAUTHORIZED,
        )
        .await;
    }
    assert_eq!(sessions.calls(), 0);
    for (final_result, status) in [
        (Ok(principal()), StatusCode::BAD_REQUEST),
        (Err(AuthError::Rejected), StatusCode::UNAUTHORIZED),
    ] {
        let sessions = Sessions::new([Ok(principal()), final_result]);
        let router = browser_router(store().await, sessions.clone(), ORIGIN).unwrap();
        error(
            router
                .oneshot(
                    request("/api/v1/me/avatar?user_id=other")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
            status,
        )
        .await;
        assert_eq!(sessions.calls(), 2);
    }
}

#[tokio::test]
async fn health_content_and_preflights_are_not_exposed() {
    let sessions = Sessions::new([
        Ok(principal()),
        Ok(principal()),
        Ok(principal()),
        Ok(principal()),
    ]);
    let app = app(sessions.clone()).await;
    for path in [
        "/internal/health/live",
        "/internal/health/ready",
        "/unknown",
    ] {
        error(
            app.clone()
                .oneshot(request(path).body(Body::empty()).unwrap())
                .await
                .unwrap(),
            StatusCode::NOT_FOUND,
        )
        .await;
    }
    let content = format!(
        "/api/v1/workspaces/{}/files/{}/content",
        principal().workspace_id,
        Uuid::from_u128(9004)
    );
    error(
        app.clone()
            .oneshot(request(&content).body(Body::empty()).unwrap())
            .await
            .unwrap(),
        StatusCode::NOT_FOUND,
    )
    .await;
    error(
        app.oneshot(
            request("/api/v1/me")
                .method("OPTIONS")
                .header(header::ORIGIN, "https://other.example.test")
                .header("access-control-request-method", "GET")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap(),
        StatusCode::METHOD_NOT_ALLOWED,
    )
    .await;
    assert_eq!(sessions.calls(), 4);
}

#[tokio::test]
async fn streamed_body_limit_and_malformed_search_errors_remain_private() {
    let path = format!("/api/v1/workspaces/{}/search", principal().workspace_id);
    for (body, status) in [
        ("{".to_owned(), StatusCode::BAD_REQUEST),
        ("x".repeat(1_048_577), StatusCode::PAYLOAD_TOO_LARGE),
    ] {
        let sessions = Sessions::new([Ok(principal()), Ok(principal())]);
        let response = app(sessions.clone())
            .await
            .oneshot(
                request(&path)
                    .method("POST")
                    .header(header::ORIGIN, ORIGIN)
                    .header("sec-fetch-site", "same-origin")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        error(response, status).await;
        assert_eq!(sessions.calls(), 2);
    }
}

#[tokio::test]
async fn api_merges_with_an_absolute_auth_router_and_its_root_fallback() {
    let sessions = Sessions::new([]);
    let auth = Router::new()
        .route(
            "/auth/slack/config",
            get(|| async { StatusCode::NO_CONTENT }),
        )
        .fallback(|| async { StatusCode::GONE });
    let merged = auth.merge(app(sessions.clone()).await);
    assert_eq!(
        merged
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/auth/slack/config")
                    .body(Body::empty())
                    .unwrap()
            )
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        merged
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/absent")
                    .body(Body::empty())
                    .unwrap()
            )
            .await
            .unwrap()
            .status(),
        StatusCode::GONE
    );
    error(
        merged
            .oneshot(
                Request::builder()
                    .uri("/api/v1/me")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap(),
        StatusCode::UNAUTHORIZED,
    )
    .await;
    assert_eq!(sessions.calls(), 0);
}

#[tokio::test]
async fn origin_configuration_rejects_non_https_and_non_origin_urls() {
    let store = store().await;
    for origin in [
        "http://archive.example.test",
        "https://archive.example.test/path",
        "https://user@archive.example.test",
        "https://archive.example.test?query",
        "https://archive.example.test#fragment",
        "https://ARCHIVE.example.test",
        "https://archive.example.test:443",
        "https://archive.example.test//",
    ] {
        assert!(matches!(
            browser_router(store.clone(), Sessions::new([]), origin),
            Err(AuthError::Configuration)
        ));
    }
    assert!(browser_router(store, Sessions::new([]), &format!("{ORIGIN}/")).is_ok());
}
