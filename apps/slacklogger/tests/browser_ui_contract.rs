//! Composed HTTP shell/auth/API checks without a database or external provider.
use std::{sync::Arc, time::Duration};

use archive_adapters::PgStore;
use archive_auth::{
    AuthError, IdentityProvider, VerifiedSlackIdentity,
    login::{LoginConfig, LoginService},
    session::{BrowserSessionPrincipal, BrowserSessionStore, IssuedBrowserSession},
};
use async_trait::async_trait;
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use sqlx::PgPool;
use tower::ServiceExt;

const ORIGIN: &str = "https://archive.example.test";

struct UnavailableProvider;
#[async_trait]
impl IdentityProvider for UnavailableProvider {
    fn authorization_url(&self, _: &str, _: &str) -> Result<String, AuthError> {
        Err(AuthError::Unavailable)
    }
    async fn verify_code(&self, _: &str, _: &str) -> Result<VerifiedSlackIdentity, AuthError> {
        Err(AuthError::Unavailable)
    }
}
struct NoSession;
#[async_trait]
impl BrowserSessionStore for NoSession {
    async fn issue(
        &self,
        _: &VerifiedSlackIdentity,
        _: Duration,
    ) -> Result<IssuedBrowserSession, AuthError> {
        Err(AuthError::Rejected)
    }
    async fn authenticate(&self, _: &[u8; 32]) -> Result<BrowserSessionPrincipal, AuthError> {
        Err(AuthError::Rejected)
    }
    async fn logout(&self, _: &[u8; 32]) -> Result<(), AuthError> {
        Ok(())
    }
}

async fn app() -> Router {
    let login = Arc::new(
        LoginService::new(
            Arc::new(UnavailableProvider),
            LoginConfig {
                allowed_identities: [("TSYNTHETIC".into(), "USYNTHETIC".into())].into(),
                ..LoginConfig::default()
            },
        )
        .unwrap(),
    );
    let sessions = Arc::new(NoSession);
    let pool = PgPool::connect_lazy("postgres://synthetic:synthetic@127.0.0.1:1/not_used").unwrap();
    pool.close().await;
    let api = slacklogger::api::browser_router(
        PgStore::new(pool, vec![7; 32]).unwrap(),
        sessions.clone(),
        ORIGIN,
    )
    .unwrap();
    let auth = archive_auth::web::router_with_sessions(login, sessions, ORIGIN).unwrap();
    slacklogger::browser_ui::attach(auth.merge(api))
}

#[tokio::test]
async fn assets_have_exact_types_headers_and_bodyless_head() {
    let app = app().await;
    for (path, media) in [
        ("/", "text/html"),
        ("/index.html", "text/html"),
        ("/app.js", "application/javascript"),
        ("/slack-mrkdwn.js", "application/javascript"),
        ("/emoji-data.js", "application/javascript"),
        ("/style.css", "text/css"),
        ("/robots.txt", "text/plain"),
    ] {
        for method in ["GET", "HEAD"] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(path)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert!(
                response.headers()[header::CONTENT_TYPE]
                    .to_str()
                    .unwrap()
                    .starts_with(media)
            );
            assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
            assert_eq!(
                response.headers()[header::REFERRER_POLICY],
                if media == "text/html" {
                    "same-origin"
                } else {
                    "no-referrer"
                }
            );
            assert_eq!(response.headers()["x-robots-tag"], "noindex, nofollow");
            assert!(!response.headers().contains_key(header::SET_COOKIE));
            let csp = response.headers()["content-security-policy"]
                .to_str()
                .unwrap();
            assert!(
                csp.contains("script-src 'self'")
                    && csp.contains("form-action 'self' https://slack.com")
            );
            assert!(!csp.contains("unsafe-inline") && !csp.contains("unsafe-eval"));
            let body = to_bytes(response.into_body(), 512 * 1024).await.unwrap();
            assert_eq!(body.is_empty(), method == "HEAD");
        }
    }
}

#[tokio::test]
async fn static_files_do_not_swallow_protected_or_unknown_routes() {
    let app = app().await;
    for (method, path, status) in [
        ("GET", "/api/v1/me", 401),
        ("GET", "/auth/slack/start", 405),
        ("POST", "/auth/slack/start", 403),
        ("POST", "/", 405),
        ("GET", "/internal/health/live", 404),
        ("GET", "/tests/browser_ui_test.cjs", 404),
        ("GET", "/.assetsignore", 404),
        ("GET", "/.env", 404),
        ("GET", "/%2e%2e/Cargo.toml", 404),
        ("GET", "/not-an-application-route", 404),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), status);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        assert!(!response.headers().contains_key(header::SET_COOKIE));
        let body = to_bytes(response.into_body(), 8192).await.unwrap();
        assert!(!String::from_utf8_lossy(&body).contains("<!doctype html>"));
    }
}

#[tokio::test]
async fn completion_keeps_its_hash_csp_and_fixed_navigation() {
    let response = app()
        .await
        .oneshot(
            Request::builder()
                .uri("/auth/slack/finish")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::REFERRER_POLICY], "no-referrer");
    let csp = response.headers()["content-security-policy"]
        .to_str()
        .unwrap();
    assert!(csp.contains("script-src 'sha256-") && !csp.contains("script-src 'self'"));
    assert!(!response.headers().contains_key(header::SET_COOKIE));
    let body = to_bytes(response.into_body(), 8192).await.unwrap();
    let html = std::str::from_utf8(&body).unwrap();
    assert!(html.contains("lang=\"ja\"") && html.contains("location.replace('/#account')"));
    for forbidden in [
        "document.cookie",
        "localStorage",
        "sessionStorage",
        "return_url",
        "Authorization",
    ] {
        assert!(!html.contains(forbidden));
    }
}
