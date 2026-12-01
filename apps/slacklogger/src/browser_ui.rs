//! Public application shell, with private content fetched only through the
//! cookie-authenticated API. No runtime data or settings are embedded in assets.

use axum::{
    Router,
    body::Body,
    extract::Request,
    http::{HeaderValue, header},
    middleware::{self, Next},
    response::Response,
    routing::get,
};

const INDEX: &str = include_str!("../web-ui/index.html");
const APP: &str = include_str!("../web-ui/app.js");
const STYLE: &str = include_str!("../web-ui/style.css");
const MARKDOWN: &str = include_str!("../web-ui/slack-mrkdwn.js");
const EMOJI: &str = include_str!("../web-ui/emoji-data.js");
const ROBOTS: &str = include_str!("../web-ui/robots.txt");
const CSP: &str = concat!(
    "default-src 'none'; script-src 'self'; style-src 'self'; ",
    "connect-src 'self'; img-src 'self'; font-src 'self'; ",
    "base-uri 'none'; form-action 'self' https://slack.com; ",
    "frame-ancestors 'none'; object-src 'none'"
);

/// Attach only these exact assets. Authentication fallbacks and finish-page CSP
/// remain owned by the authentication router; there is no SPA fallback.
pub fn attach(routes: Router) -> Router {
    routes
        .merge(
            Router::new()
                .route(
                    "/",
                    get(|| async { asset("text/html; charset=utf-8", INDEX) }),
                )
                .route(
                    "/index.html",
                    get(|| async { asset("text/html; charset=utf-8", INDEX) }),
                )
                .route(
                    "/app.js",
                    get(|| async { asset("application/javascript; charset=utf-8", APP) }),
                )
                .route(
                    "/style.css",
                    get(|| async { asset("text/css; charset=utf-8", STYLE) }),
                )
                .route(
                    "/slack-mrkdwn.js",
                    get(|| async { asset("application/javascript; charset=utf-8", MARKDOWN) }),
                )
                .route(
                    "/emoji-data.js",
                    get(|| async { asset("application/javascript; charset=utf-8", EMOJI) }),
                )
                .route(
                    "/robots.txt",
                    get(|| async { asset("text/plain; charset=utf-8", ROBOTS) }),
                ),
        )
        .layer(middleware::from_fn(headers))
}

fn asset(content_type: &'static str, source: &'static str) -> Response {
    let mut response = Response::new(Body::from(source));
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    response
}

async fn headers(request: Request, next: Next) -> Response {
    // A native form POST under no-referrer can send Origin: null. Keep its
    // same-origin proof without sending a Referer to Slack or other origins.
    let referrer = if matches!(request.uri().path(), "/" | "/index.html") {
        "same-origin"
    } else {
        "no-referrer"
    };
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    // Keep the dedicated hash-only script permission on the completion page.
    headers
        .entry("content-security-policy")
        .or_insert(HeaderValue::from_static(CSP));
    for (name, value) in [
        ("cache-control", "no-store"),
        ("pragma", "no-cache"),
        ("x-content-type-options", "nosniff"),
        ("x-frame-options", "DENY"),
        ("referrer-policy", referrer),
        ("cross-origin-resource-policy", "same-origin"),
        ("x-robots-tag", "noindex, nofollow"),
        (
            "permissions-policy",
            "camera=(), microphone=(), geolocation=()",
        ),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    response
}
