//! Opt-in, same-origin development UI for the authenticated D0 API.
//!
//! The UI is compiled into the binary and is deliberately not mounted by the
//! default API router. Its assets contain no credentials or external
//! dependencies; this layer adds browser security and no-store headers to the
//! API responses as well as the static files when explicitly enabled.

use axum::{
    Router,
    body::Body,
    extract::Request,
    http::{HeaderValue, header},
    middleware::{self, Next},
    response::Response,
    routing::get,
};

const INDEX_HTML: &str = include_str!("../dev-ui/index.html");
const APP_JS: &str = include_str!("../dev-ui/app.js");
const STYLE_CSS: &str = include_str!("../dev-ui/style.css");

const CONTENT_SECURITY_POLICY: &str = concat!(
    "default-src 'self'; ",
    "script-src 'self'; ",
    "style-src 'self'; ",
    "connect-src 'self'; ",
    "img-src 'self'; ",
    "font-src 'self'; ",
    "media-src 'none'; ",
    "object-src 'none'; ",
    "frame-src 'none'; ",
    "worker-src 'none'; ",
    "manifest-src 'none'; ",
    "base-uri 'none'; ",
    "form-action 'self'; ",
    "frame-ancestors 'none'"
);

/// Merge the static UI into the API router. Call this only for the explicit
/// `serve --dev-ui` option; the normal API router remains unchanged.
pub fn attach(api: Router) -> Router {
    api.merge(static_router())
        .layer(middleware::from_fn(add_browser_security_headers))
}

fn static_router() -> Router {
    Router::new()
        .route("/", get(index))
        .route("/app.js", get(app_js))
        .route("/style.css", get(style_css))
}

async fn index() -> Response {
    static_asset("text/html; charset=utf-8", INDEX_HTML)
}

async fn app_js() -> Response {
    static_asset("application/javascript; charset=utf-8", APP_JS)
}

async fn style_css() -> Response {
    static_asset("text/css; charset=utf-8", STYLE_CSS)
}

fn static_asset(content_type: &'static str, source: &'static str) -> Response {
    let mut response = Response::new(Body::from(source));
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    response
}

async fn add_browser_security_headers(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    headers.insert(header::EXPIRES, HeaderValue::from_static("0"));
    headers.insert(
        header::HeaderName::from_static("content-security-policy"),
        HeaderValue::from_static(CONTENT_SECURITY_POLICY),
    );
    headers.insert(
        header::HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::HeaderName::from_static("x-frame-options"),
        HeaderValue::from_static("DENY"),
    );
    headers.insert(
        header::HeaderName::from_static("referrer-policy"),
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        header::HeaderName::from_static("cross-origin-resource-policy"),
        HeaderValue::from_static("same-origin"),
    );
    headers.insert(
        header::HeaderName::from_static("permissions-policy"),
        HeaderValue::from_static("camera=(), microphone=(), geolocation=()"),
    );
    response
}
