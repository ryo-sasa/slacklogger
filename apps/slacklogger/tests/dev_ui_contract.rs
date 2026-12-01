use axum::{
    body::Body,
    http::{Request, StatusCode},
    response::Response,
};
use http_body_util::BodyExt;
use slacklogger::{api, dev_ui};
use sqlx::PgPool;
use tower::ServiceExt;

fn test_store() -> archive_adapters::PgStore {
    let pool = PgPool::connect_lazy(
        "postgres://slacklogger_test:slacklogger_test@127.0.0.1:55432/slacklogger_test",
    )
    .expect("lazy pool should accept a valid URL without connecting");
    archive_adapters::PgStore::new(pool, vec![5; 32]).expect("cursor key is long enough")
}

fn app_with_dev_ui() -> axum::Router {
    dev_ui::attach(api::router(test_store()))
}

async fn response_text(response: Response) -> String {
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("response body should be readable")
        .to_bytes();
    String::from_utf8(bytes.to_vec()).expect("static asset should be UTF-8")
}

#[tokio::test]
async fn opt_in_assets_are_same_origin_uncached_and_restricted_by_csp() {
    let app = app_with_dev_ui();
    for (path, content_type) in [
        ("/", "text/html"),
        ("/app.js", "application/javascript"),
        ("/style.css", "text/css"),
    ] {
        let response = app
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK, "{path}");
        assert!(
            response
                .headers()
                .get("content-type")
                .and_then(|value| value.to_str().ok())
                .is_some_and(|value| value.starts_with(content_type))
        );
        assert_eq!(
            response
                .headers()
                .get("cache-control")
                .and_then(|value| value.to_str().ok()),
            Some("no-store")
        );
        assert_eq!(
            response
                .headers()
                .get("x-content-type-options")
                .and_then(|value| value.to_str().ok()),
            Some("nosniff")
        );
        assert_eq!(
            response
                .headers()
                .get("referrer-policy")
                .and_then(|value| value.to_str().ok()),
            Some("no-referrer")
        );
        assert!(
            response
                .headers()
                .get("access-control-allow-origin")
                .is_none()
        );
        let policy = response
            .headers()
            .get("content-security-policy")
            .expect("UI response should carry a CSP")
            .to_str()
            .unwrap();
        assert!(policy.contains("default-src 'self'"));
        assert!(policy.contains("connect-src 'self'"));
        assert!(policy.contains("object-src 'none'"));
        assert!(policy.contains("frame-ancestors 'none'"));
        assert!(!policy.contains("unsafe-inline"));

        let asset = response_text(response).await;
        assert!(
            !asset.contains("https://"),
            "external resources are not allowed in {path}"
        );
        assert!(
            !asset.contains("http://"),
            "external resources are not allowed in {path}"
        );
        if path == "/" {
            assert!(asset.contains("<script defer src=\"/app.js\"></script>"));
            assert!(!asset.contains("<script>"));
            assert!(!asset.contains(" onclick="));
            assert!(asset.contains("method=\"post\" action=\"/\""));
            assert!(asset.contains("D0・合成データのみ"));
            assert!(asset.contains("G05 未合格"));
            assert!(asset.contains("R0 NO-GO"));
        }
        if path == "/app.js" {
            assert!(asset.contains("headers.set(\"Authorization\", `Bearer ${token}`)"));
            assert!(!asset.contains("localStorage"));
            assert!(!asset.contains("sessionStorage"));
            assert!(!asset.contains("console."));
            assert!(!asset.contains("innerHTML"));
            assert!(!asset.contains("searchParams.set(\"token\""));
        }
    }
}

#[tokio::test]
async fn api_router_is_unchanged_without_ui_and_ui_does_not_bypass_authentication() {
    let response = api::router(test_store())
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    for path in ["/api/v1/me", "/api/v1/dev-ui/token"] {
        let response = app_with_dev_ui()
            .oneshot(
                Request::builder()
                    .uri(path)
                    .header("x-user-id", "00000000-0000-4000-8000-000000000001")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
        let body = response_text(response).await;
        assert!(body.contains("authentication_required"));
        assert!(!body.contains("00000000-0000-4000-8000-000000000001"));
    }
}
