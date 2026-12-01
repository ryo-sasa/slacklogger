//! Bounded browser transport for login transactions and browser sessions.
//!
//! Contract: GET config/finish/callback, POST start/callback/complete/logout beneath
//! `/auth/slack`. Start, complete and logout require the exact configured Origin.
//! Complete accepts an **empty body**, not JSON: state comes exclusively from
//! `__Host-slacklogger-login-state`, and browser proof exclusively from the
//! original `__Host-slacklogger-login-browser` cookie. Callback sets only state;
//! it never creates browser proof or a session. The fixed finish page posts
//! completion without reading any cookie. Only GET callback accepts a query,
//! parsed exactly like the POST form; neither accepts mixed query/body input.
//! Callback HEAD is explicitly rejected without consuming state. No return URLs.
//!
//! All three owned cookies are Secure, HttpOnly, Path=/, SameSite=Lax, without
//! Domain. Login/state Max-Age is 300 seconds (the service may expire sooner);
//! session Max-Age follows the issuing store's TTL. Successful completion and logout
//! clear the transient cookies. Session values never appear in response bodies.
//!
//! Configure the provider with the same public origin plus CALLBACK_PATH. This
//! router does not bind a listener, trust forwarded identity/Authorization, or
//! expose archive routes. `authenticate` is M1 memory-only; DB-backed APIs must use
//! `session_cookie_digest` and the same external store, then current DB/channel
//! grants per request. Runtime ingress must
//! separately bound concurrency/rate/header sizes and avoid logging URLs, bodies,
//! cookies, authorization redirects or provider responses. Synthetic router
//! tests do not establish real-browser SameSite/HTTPS, Slack or DB behavior.

use crate::{
    AuthError, CALLBACK_PATH, VerifiedSlackIdentity,
    login::LoginService,
    session::{BrowserSessionStore, session_digest},
};
use axum::{
    Extension, Json, Router,
    body::{Body, Bytes, to_bytes},
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use openidconnect::url::{Url, form_urlencoded};
use sha2::{Digest, Sha256};
use std::{sync::Arc, time::Duration};

pub const BROWSER_COOKIE: &str = "__Host-slacklogger-login-browser";
pub const STATE_COOKIE: &str = "__Host-slacklogger-login-state";
pub const SESSION_COOKIE: &str = "__Host-slacklogger-session";
const BODY_LIMIT: usize = 16 * 1024;
const COOKIE_LIMIT: usize = 8 * 1024;
const SESSION_STORE_TIMEOUT: Duration = Duration::from_secs(5);
const FINISH_PATH: &str = "/auth/slack/finish";
const FINISH_SCRIPT: &str = "const controller=new AbortController();const timer=setTimeout(()=>controller.abort(),15000);fetch('/auth/slack/complete',{method:'POST',credentials:'same-origin',cache:'no-store',redirect:'error',signal:controller.signal}).then(r=>{if(r.status===204){document.getElementById('status').textContent='ログインしました。画面を開いています。';location.replace('/#account');}else{document.getElementById('status').textContent='ログインを完了できませんでした。最初の画面からやり直してください。';}}).catch(()=>{document.getElementById('status').textContent='接続を確認して、最初の画面からやり直してください。';}).finally(()=>clearTimeout(timer));";

#[derive(Clone)]
struct WebState {
    service: Arc<LoginService>,
    // None is explicitly the M1 memory prototype; Some is the sole session
    // authority for completion/logout and must also be shared with the API.
    sessions: Option<Arc<dyn BrowserSessionStore>>,
    origin: String,
    csp: HeaderValue,
}

// Deliberately not Debug: these fields contain opaque authentication secrets.
#[derive(Clone, Default)]
struct Cookies {
    browser: Option<String>,
    state: Option<String>,
    session: Option<String>,
}

#[derive(Clone)]
struct Input {
    cookies: Cookies,
    // Bounded body, or the bounded query exclusively for GET callback.
    body: Bytes,
}

/// Construct routes only. Origin must be canonical HTTPS, with optional `/` and
/// no credentials, query, fragment or other path; request Host is never used.
pub fn router(service: Arc<LoginService>, public_origin: &str) -> Result<Router, AuthError> {
    router_with_storage(service, None, public_origin)
}

/// Use external storage as the session authority. A completion is consumed before
/// awaiting storage; only a committed issue may return a session cookie.
pub fn router_with_sessions(
    service: Arc<LoginService>,
    sessions: Arc<dyn BrowserSessionStore>,
    public_origin: &str,
) -> Result<Router, AuthError> {
    router_with_storage(service, Some(sessions), public_origin)
}

fn router_with_storage(
    service: Arc<LoginService>,
    sessions: Option<Arc<dyn BrowserSessionStore>>,
    public_origin: &str,
) -> Result<Router, AuthError> {
    let origin = configured_origin(public_origin)?;
    let hash = STANDARD.encode(Sha256::digest(FINISH_SCRIPT.as_bytes()));
    let csp = HeaderValue::from_str(&format!(
        "default-src 'none'; script-src 'sha256-{hash}'; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'; object-src 'none'"
    )).map_err(|_| AuthError::Configuration)?;
    let state = WebState {
        service,
        sessions,
        origin,
        csp,
    };
    Ok(Router::new()
        .route("/auth/slack/config", get(config))
        .route("/auth/slack/start", post(start))
        .route(
            CALLBACK_PATH,
            get(callback)
                .post(callback)
                .head(|| async { failure(StatusCode::METHOD_NOT_ALLOWED) }),
        )
        .route(FINISH_PATH, get(finish))
        .route("/auth/slack/complete", post(complete))
        .route("/auth/slack/logout", post(logout))
        .fallback(|| async { failure(StatusCode::NOT_FOUND) })
        .method_not_allowed_fallback(|| async { failure(StatusCode::METHOD_NOT_ALLOWED) })
        .layer(middleware::from_fn_with_state(state.clone(), boundary))
        .with_state(state))
}

fn configured_origin(value: &str) -> Result<String, AuthError> {
    if value.len() > 2048 {
        return Err(AuthError::Configuration);
    }
    let url = Url::parse(value).map_err(|_| AuthError::Configuration)?;
    if url.scheme() != "https"
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path() != "/"
    {
        return Err(AuthError::Configuration);
    }
    let origin = url.origin().ascii_serialization();
    // Reject URL parser repairs/normalization (userinfo, backslashes, dot paths,
    // whitespace and default-port aliases), rather than silently accepting them.
    if value != origin && value != format!("{origin}/") {
        return Err(AuthError::Configuration);
    }
    Ok(origin)
}

async fn boundary(State(state): State<WebState>, request: Request, next: Next) -> Response {
    let mut response = bounded_request(&state, request, next).await;
    // Wrap routing/extraction errors too; do not forward framework error bodies.
    if response.status().is_client_error() || response.status().is_server_error() {
        response = failure(response.status());
    }
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    headers.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    headers.insert("x-frame-options", HeaderValue::from_static("DENY"));
    headers.insert(
        "x-robots-tag",
        HeaderValue::from_static("noindex, nofollow"),
    );
    headers.insert("content-security-policy", state.csp);
    response
}

async fn bounded_request(state: &WebState, request: Request, next: Next) -> Response {
    let is_callback = request.uri().path() == CALLBACK_PATH;
    // Axum GET also handles HEAD by default. Reject before parsing or reading
    // input, including malformed/oversized queries, so HEAD cannot claim state.
    if is_callback && request.method() == Method::HEAD {
        return failure(StatusCode::METHOD_NOT_ALLOWED);
    }
    let query_callback = is_callback && request.method() == Method::GET;
    if request.uri().query().is_some() && !query_callback {
        return failure(StatusCode::BAD_REQUEST);
    }
    if query_callback {
        if request.uri().query().map_or(0, str::len) > BODY_LIMIT {
            return failure(StatusCode::PAYLOAD_TOO_LARGE);
        }
        if !callback_navigation(request.headers()) {
            return failure(StatusCode::FORBIDDEN);
        }
    }
    let cookies = match parse_cookies(request.headers()) {
        Ok(cookies) => cookies,
        Err(_) => return failure(StatusCode::BAD_REQUEST),
    };
    if request.method() == Method::POST
        && matches!(
            request.uri().path(),
            "/auth/slack/start" | "/auth/slack/complete" | "/auth/slack/logout"
        )
        && !same_origin(request.headers(), &state.origin)
    {
        return failure(StatusCode::FORBIDDEN);
    }
    let (mut parts, body) = request.into_parts();
    // Count actual streamed bytes, independently of Content-Length. A timeout
    // bounds slow/stalled request bodies; LoginService bounds provider waits.
    let body = match tokio::time::timeout(Duration::from_secs(5), to_bytes(body, BODY_LIMIT)).await
    {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(_)) => return failure(StatusCode::PAYLOAD_TOO_LARGE),
        Err(_) => return failure(StatusCode::REQUEST_TIMEOUT),
    };
    if (!is_callback || query_callback) && !body.is_empty() {
        return failure(StatusCode::BAD_REQUEST);
    }
    let body = if query_callback {
        Bytes::copy_from_slice(parts.uri.query().unwrap_or("").as_bytes())
    } else {
        body
    };
    parts.extensions.insert(Input { cookies, body });
    next.run(Request::from_parts(parts, Body::empty())).await
}

fn same_origin(headers: &HeaderMap, origin: &str) -> bool {
    let mut origins = headers.get_all(header::ORIGIN).iter();
    if origins.next().and_then(|v| v.to_str().ok()) != Some(origin) || origins.next().is_some() {
        return false;
    }
    let mut sites = headers.get_all("sec-fetch-site").iter();
    // Older clients may omit Fetch Metadata; exact Origin remains mandatory.
    let allowed = match sites.next() {
        None => true,
        Some(value) => value.as_bytes() == b"same-origin",
    };
    allowed && sites.next().is_none()
}

fn callback_navigation(headers: &HeaderMap) -> bool {
    // Cross-site top-level redirects normally omit Origin. Metadata is only a
    // transport restriction, never identity proof; state/nonce and the original
    // browser secret remain authoritative. Do not change POST form_post policy.
    let mut origins = headers.get_all(header::ORIGIN).iter();
    if let Some(origin) = origins.next() {
        let Ok(origin) = origin.to_str() else {
            return false;
        };
        if !configured_origin(origin).is_ok_and(|canonical| canonical == origin) {
            return false;
        }
    }
    if origins.next().is_some() {
        return false;
    }
    for (name, allowed) in [
        ("sec-fetch-mode", &["navigate"][..]),
        ("sec-fetch-dest", &["document"][..]),
        (
            "sec-fetch-site",
            &["cross-site", "same-site", "same-origin", "none"][..],
        ),
    ] {
        let mut values = headers.get_all(name).iter();
        if let Some(value) = values.next()
            && !value.to_str().is_ok_and(|value| allowed.contains(&value))
        {
            return false;
        }
        if values.next().is_some() {
            return false;
        }
    }
    true
}

fn parse_cookies(headers: &HeaderMap) -> Result<Cookies, AuthError> {
    let mut cookies = Cookies::default();
    let mut size = 0usize;
    for header in headers.get_all(header::COOKIE) {
        size = size
            .checked_add(header.as_bytes().len())
            .ok_or(AuthError::Rejected)?;
        if size > COOKIE_LIMIT {
            return Err(AuthError::Rejected);
        }
        let raw = header.to_str().map_err(|_| AuthError::Rejected)?;
        for pair in raw.split(';') {
            let pair = pair.trim_matches(' ');
            let (name, value) = pair.split_once('=').ok_or(AuthError::Rejected)?;
            if name.is_empty()
                || !name.bytes().all(cookie_name_byte)
                || !value.bytes().all(cookie_value_byte)
            {
                return Err(AuthError::Rejected);
            }
            let slot = match name {
                BROWSER_COOKIE => &mut cookies.browser,
                STATE_COOKIE => &mut cookies.state,
                SESSION_COOKIE => &mut cookies.session,
                _ => continue,
            };
            if slot.is_some() || !opaque_token(value) {
                return Err(AuthError::Rejected);
            }
            *slot = Some(value.to_owned());
        }
    }
    Ok(cookies)
}

fn cookie_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte)
}

fn cookie_value_byte(byte: u8) -> bool {
    matches!(byte, 0x21 | 0x23..=0x2b | 0x2d..=0x3a | 0x3c..=0x5b | 0x5d..=0x7e)
}

fn opaque_token(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// Extract exactly one valid session token using the shared strict cookie parser.
/// Returns only its digest; the caller must authenticate against the external
/// session store and enforce its own Origin/Authorization and archive grants.
pub fn session_cookie_digest(headers: &HeaderMap) -> Result<[u8; 32], AuthError> {
    let cookies = parse_cookies(headers)?;
    session_digest(cookies.session.as_deref().ok_or(AuthError::Rejected)?)
}

/// M1 memory-only: never use for a router configured with external sessions.
/// Authenticate only the bounded, unambiguous session cookie. Authorization and
/// forwarded/user headers are ignored. This is NOT archive authorization: the
/// caller must resolve this identity and check current DB grants for each use.
pub fn authenticate(
    service: &LoginService,
    headers: &HeaderMap,
) -> Result<VerifiedSlackIdentity, AuthError> {
    let cookies = parse_cookies(headers)?;
    service.authenticate(cookies.session.as_deref().ok_or(AuthError::Rejected)?)
}

async fn config(State(state): State<WebState>) -> Response {
    Json(serde_json::json!({
        "start": "/auth/slack/start",
        "callback_url": format!("{}{CALLBACK_PATH}", state.origin),
        "finish": FINISH_PATH,
        "complete": "/auth/slack/complete",
        "logout": "/auth/slack/logout",
        "completion": "http_only_cookie"
    }))
    .into_response()
}

async fn start(State(state): State<WebState>) -> Response {
    let login = match state.service.begin() {
        Ok(login) => login,
        Err(error) => return service_failure(error),
    };
    // The configured IdentityProvider owns validation of its authorization URL.
    let mut location = match HeaderValue::from_str(login.authorization_url()) {
        Ok(value) => value,
        Err(_) => return service_failure(AuthError::Unavailable),
    };
    location.set_sensitive(true);
    let mut response = StatusCode::SEE_OTHER.into_response();
    response.headers_mut().insert(header::LOCATION, location);
    set_cookie(&mut response, BROWSER_COOKIE, login.browser_secret(), 300);
    clear_cookie(&mut response, STATE_COOKIE);
    response
}

async fn callback(
    State(state): State<WebState>,
    method: Method,
    headers: HeaderMap,
    Extension(input): Extension<Input>,
) -> Response {
    if method == Method::POST && !form_content_type(&headers) {
        return failure(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }
    let (login_state, code) = match callback_form(&input.body) {
        Ok(form) => form,
        Err(_) => return failure(StatusCode::BAD_REQUEST),
    };
    // An explicit provider error is represented by an empty code. The service
    // consumes a pending state without contacting the provider in that case.
    if let Err(error) = state
        .service
        .callback(&login_state, code.as_deref().unwrap_or(""))
        .await
    {
        return service_failure(error);
    }
    let mut response = StatusCode::SEE_OTHER.into_response();
    response
        .headers_mut()
        .insert(header::LOCATION, HeaderValue::from_static(FINISH_PATH));
    set_cookie(&mut response, STATE_COOKIE, &login_state, 300);
    response
}

fn form_content_type(headers: &HeaderMap) -> bool {
    let mut values = headers.get_all(header::CONTENT_TYPE).iter();
    let Some(value) = values.next().and_then(|v| v.to_str().ok()) else {
        return false;
    };
    if values.next().is_some() {
        return false;
    }
    let mut parts = value.split(';');
    if !parts
        .next()
        .unwrap_or("")
        .trim()
        .eq_ignore_ascii_case("application/x-www-form-urlencoded")
    {
        return false;
    }
    match (parts.next(), parts.next()) {
        (None, None) => true,
        (Some(charset), None) => charset.trim().eq_ignore_ascii_case("charset=utf-8"),
        _ => false,
    }
}

fn callback_form(body: &[u8]) -> Result<(String, Option<String>), AuthError> {
    if body.is_empty() || body.len() > BODY_LIMIT {
        return Err(AuthError::Rejected);
    }
    // url's forgiving parser otherwise repairs invalid percent escapes/UTF-8.
    for (index, byte) in body.iter().enumerate() {
        if *byte == b'%'
            && (index + 2 >= body.len()
                || !body[index + 1].is_ascii_hexdigit()
                || !body[index + 2].is_ascii_hexdigit())
        {
            return Err(AuthError::Rejected);
        }
    }
    let mut state = None;
    let mut code = None;
    let mut error = None;
    if body
        .split(|b| *b == b'&')
        .any(|part| part.is_empty() || !part.contains(&b'='))
    {
        return Err(AuthError::Rejected);
    }
    for (name, value) in form_urlencoded::parse(body) {
        if value.is_empty()
            || value.len() > 4096
            || value.chars().any(|c| c.is_control() || c == '\u{fffd}')
        {
            return Err(AuthError::Rejected);
        }
        let slot = match name.as_ref() {
            "state" => &mut state,
            "code" => &mut code,
            "error" => &mut error,
            _ => return Err(AuthError::Rejected),
        };
        if slot.is_some() {
            return Err(AuthError::Rejected);
        }
        *slot = Some(value.into_owned());
    }
    let state = state
        .filter(|v| opaque_token(v))
        .ok_or(AuthError::Rejected)?;
    if code.is_some() == error.is_some() {
        return Err(AuthError::Rejected);
    }
    Ok((state, code))
}

async fn finish() -> Response {
    Html(format!("<!doctype html><html lang=\"ja\"><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>ログイン中 — SlackLogger</title><main><h1>SlackLogger</h1><p id=\"status\" role=\"status\">ログインを確認しています。</p><p><a href=\"/\">最初の画面に戻る</a></p><noscript>ログインの完了にはJavaScriptが必要です。</noscript></main><script>{FINISH_SCRIPT}</script></html>")).into_response()
}

async fn complete(State(state): State<WebState>, Extension(input): Extension<Input>) -> Response {
    let (Some(login_state), Some(browser)) = (input.cookies.state, input.cookies.browser) else {
        return failure(StatusCode::BAD_REQUEST);
    };
    let mut response = StatusCode::NO_CONTENT.into_response();
    if let Some(sessions) = &state.sessions {
        let (identity, ttl) = match state.service.consume_verified(&login_state, &browser) {
            Ok(verified) => verified,
            Err(error) => return service_failure(error),
        };
        let session =
            match tokio::time::timeout(SESSION_STORE_TIMEOUT, sessions.issue(&identity, ttl))
                .await
                .unwrap_or(Err(AuthError::Unavailable))
            {
                Ok(session) => session,
                Err(error) => return service_failure(error),
            };
        set_cookie(
            &mut response,
            SESSION_COOKIE,
            session.secret(),
            session.ttl().as_secs(),
        );
    } else {
        let session = match state.service.complete(&login_state, &browser) {
            Ok(session) => session,
            Err(error) => return service_failure(error),
        };
        set_cookie(
            &mut response,
            SESSION_COOKIE,
            session.secret(),
            session.ttl().as_secs(),
        );
    }
    clear_cookie(&mut response, BROWSER_COOKIE);
    clear_cookie(&mut response, STATE_COOKIE);
    response
}

async fn logout(State(state): State<WebState>, Extension(input): Extension<Input>) -> Response {
    if let Some(session) = input.cookies.session {
        let result = if let Some(sessions) = &state.sessions {
            let digest = match session_digest(&session) {
                Ok(digest) => digest,
                Err(error) => return service_failure(error),
            };
            tokio::time::timeout(SESSION_STORE_TIMEOUT, sessions.logout(&digest))
                .await
                .unwrap_or(Err(AuthError::Unavailable))
        } else {
            state.service.logout(&session)
        };
        if let Err(error) = result {
            return service_failure(error);
        }
    }
    let mut response = StatusCode::NO_CONTENT.into_response();
    for name in [BROWSER_COOKIE, STATE_COOKIE, SESSION_COOKIE] {
        clear_cookie(&mut response, name);
    }
    response
}

fn set_cookie(response: &mut Response, name: &str, value: &str, max_age: u64) {
    // Names are fixed; values are server-generated lowercase hex (or empty).
    if let Ok(mut header) = HeaderValue::from_str(&format!(
        "{name}={value}; Secure; HttpOnly; Path=/; SameSite=Lax; Max-Age={max_age}"
    )) {
        header.set_sensitive(true);
        response.headers_mut().append(header::SET_COOKIE, header);
    }
}

fn clear_cookie(response: &mut Response, name: &str) {
    set_cookie(response, name, "", 0);
}

fn service_failure(error: AuthError) -> Response {
    failure(match error {
        AuthError::Rejected => StatusCode::BAD_REQUEST,
        _ => StatusCode::SERVICE_UNAVAILABLE,
    })
}

fn failure(status: StatusCode) -> Response {
    let message = if status.is_server_error() {
        "auth_unavailable"
    } else {
        "auth_request_rejected"
    };
    (status, Json(serde_json::json!({"error": message}))).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        IdentityProvider,
        login::LoginConfig,
        session::{BrowserSessionPrincipal, IssuedBrowserSession, new_session_secret},
    };
    use async_trait::async_trait;
    use axum::body::HttpBody;
    use http_body_util::{BodyExt, Full};
    use std::{
        collections::{BTreeSet, HashMap},
        sync::{
            Mutex,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
    };
    use tokio::sync::Semaphore;
    use tower::ServiceExt;
    use uuid::Uuid;

    const ORIGIN: &str = "https://archive.synthetic.invalid";

    #[derive(Default)]
    struct Fake {
        nonces: Mutex<BTreeSet<String>>,
        calls: AtomicUsize,
    }

    #[async_trait]
    impl IdentityProvider for Fake {
        fn authorization_url(&self, state: &str, nonce: &str) -> Result<String, AuthError> {
            self.nonces.lock().unwrap().insert(nonce.into());
            Ok(format!(
                "https://provider.synthetic.invalid/authorize?state={state}&nonce={nonce}"
            ))
        }

        async fn verify_code(
            &self,
            code: &str,
            nonce: &str,
        ) -> Result<VerifiedSlackIdentity, AuthError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if !self.nonces.lock().unwrap().remove(nonce) {
                return Err(AuthError::Rejected);
            }
            match code {
                "synthetic-a" => Ok(VerifiedSlackIdentity::synthetic("T_SYN", "U_A")),
                "synthetic-b" => Ok(VerifiedSlackIdentity::synthetic("T_SYN", "U_B")),
                "synthetic-denied" => Ok(VerifiedSlackIdentity::synthetic("T_OTHER", "U_A")),
                "synthetic-unavailable" => Err(AuthError::Unavailable),
                _ => Err(AuthError::Rejected),
            }
        }
    }

    fn fixture() -> (Router, Arc<LoginService>, Arc<Fake>) {
        let fake = Arc::new(Fake::default());
        let cfg = LoginConfig {
            allowed_identities: [
                ("T_SYN".into(), "U_A".into()),
                ("T_SYN".into(), "U_B".into()),
            ]
            .into(),
            ..LoginConfig::default()
        };
        let service = Arc::new(LoginService::new(fake.clone(), cfg).unwrap());
        (router(service.clone(), ORIGIN).unwrap(), service, fake)
    }

    struct ExternalSessions {
        committed: Mutex<HashMap<[u8; 32], BrowserSessionPrincipal>>,
        events: Mutex<Vec<&'static str>>,
        requested_ttls: Mutex<Vec<Duration>>,
        logout_digests: Mutex<Vec<[u8; 32]>>,
        fail_issue: AtomicBool,
        fail_logout: AtomicBool,
        hold_issue: AtomicBool,
        hold_logout: AtomicBool,
        entered: Semaphore,
        release: Semaphore,
    }

    impl ExternalSessions {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                committed: Mutex::new(HashMap::new()),
                events: Mutex::new(Vec::new()),
                requested_ttls: Mutex::new(Vec::new()),
                logout_digests: Mutex::new(Vec::new()),
                fail_issue: AtomicBool::new(false),
                fail_logout: AtomicBool::new(false),
                hold_issue: AtomicBool::new(false),
                hold_logout: AtomicBool::new(false),
                entered: Semaphore::new(0),
                release: Semaphore::new(0),
            })
        }
    }

    #[async_trait]
    impl BrowserSessionStore for ExternalSessions {
        async fn issue(
            &self,
            identity: &VerifiedSlackIdentity,
            ttl: Duration,
        ) -> Result<IssuedBrowserSession, AuthError> {
            self.events.lock().unwrap().push("issue");
            self.requested_ttls.lock().unwrap().push(ttl);
            self.entered.add_permits(1);
            if self.hold_issue.load(Ordering::SeqCst) {
                self.release.acquire().await.unwrap().forget();
            }
            if self.fail_issue.load(Ordering::SeqCst) {
                self.events.lock().unwrap().push("commit_failed");
                return Err(AuthError::Unavailable);
            }
            let user = match (identity.team_id(), identity.user_id()) {
                ("T_SYN", "U_A") => 1,
                ("T_SYN", "U_B") => 2,
                _ => return Err(AuthError::Rejected),
            };
            let session =
                IssuedBrowserSession::new(new_session_secret(), ttl.min(Duration::from_secs(60)))?;
            self.committed.lock().unwrap().insert(
                session_digest(session.secret())?,
                BrowserSessionPrincipal {
                    principal_id: Uuid::from_u128(user),
                    workspace_id: Uuid::from_u128(10),
                    identity_link_id: Uuid::from_u128(user + 20),
                },
            );
            self.events.lock().unwrap().push("committed");
            Ok(session)
        }

        async fn authenticate(
            &self,
            digest: &[u8; 32],
        ) -> Result<BrowserSessionPrincipal, AuthError> {
            self.committed
                .lock()
                .unwrap()
                .get(digest)
                .copied()
                .ok_or(AuthError::Rejected)
        }

        async fn logout(&self, digest: &[u8; 32]) -> Result<(), AuthError> {
            self.logout_digests.lock().unwrap().push(*digest);
            self.entered.add_permits(1);
            if self.hold_logout.load(Ordering::SeqCst) {
                self.release.acquire().await.unwrap().forget();
            }
            if self.fail_logout.load(Ordering::SeqCst) {
                return Err(AuthError::Unavailable);
            }
            self.committed.lock().unwrap().remove(digest);
            Ok(())
        }
    }

    fn external_fixture() -> (Router, Arc<LoginService>, Arc<ExternalSessions>) {
        let (_, service, _) = fixture();
        let sessions = ExternalSessions::new();
        let app = router_with_sessions(service.clone(), sessions.clone(), ORIGIN).unwrap();
        (app, service, sessions)
    }

    fn cookie_digest(cookie: &str) -> [u8; 32] {
        let mut headers = HeaderMap::new();
        headers.insert(header::COOKIE, HeaderValue::from_str(cookie).unwrap());
        session_cookie_digest(&headers).unwrap()
    }

    fn request(method: Method, path: &str, body: impl Into<Body>) -> Request {
        Request::builder()
            .method(method)
            .uri(path)
            .body(body.into())
            .unwrap()
    }

    fn local_post(path: &str, cookie: Option<&str>) -> Request {
        let mut request = request(Method::POST, path, Body::empty());
        request
            .headers_mut()
            .insert(header::ORIGIN, HeaderValue::from_static(ORIGIN));
        request
            .headers_mut()
            .insert("sec-fetch-site", HeaderValue::from_static("same-origin"));
        if let Some(cookie) = cookie {
            request
                .headers_mut()
                .insert(header::COOKIE, HeaderValue::from_str(cookie).unwrap());
        }
        request
    }

    fn callback_request(body: String) -> Request {
        let mut request = request(Method::POST, CALLBACK_PATH, body);
        request.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/x-www-form-urlencoded"),
        );
        // A real form_post need not send the original Lax browser cookie.
        request.headers_mut().insert(
            header::ORIGIN,
            HeaderValue::from_static("https://provider.synthetic.invalid"),
        );
        request
            .headers_mut()
            .insert("sec-fetch-site", HeaderValue::from_static("cross-site"));
        request
    }

    fn callback_get_request(query: &str) -> Request {
        let mut request = request(
            Method::GET,
            &format!("{CALLBACK_PATH}?{query}"),
            Body::empty(),
        );
        // Browser navigation redirects may omit Origin and the Lax cookies.
        for (name, value) in [
            ("sec-fetch-site", "cross-site"),
            ("sec-fetch-mode", "navigate"),
            ("sec-fetch-dest", "document"),
        ] {
            request
                .headers_mut()
                .insert(name, HeaderValue::from_static(value));
        }
        request
    }

    fn security_headers(response: &Response) {
        let headers = response.headers();
        assert_eq!(headers[header::CACHE_CONTROL], "no-store");
        assert_eq!(headers["referrer-policy"], "no-referrer");
        assert_eq!(headers["x-content-type-options"], "nosniff");
        assert_eq!(headers["x-frame-options"], "DENY");
        assert_eq!(headers["x-robots-tag"], "noindex, nofollow");
        let csp = headers["content-security-policy"].to_str().unwrap();
        assert!(csp.contains("frame-ancestors 'none'"));
        assert!(csp.contains("default-src 'none'"));
        assert!(!csp.contains("unsafe-inline"));
        assert!(!headers.contains_key("access-control-allow-origin"));
    }

    async fn send(app: &Router, request: Request) -> Response {
        let response = app.clone().oneshot(request).await.unwrap();
        security_headers(&response);
        response
    }

    async fn text(response: Response) -> String {
        String::from_utf8(
            to_bytes(response.into_body(), 32 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap()
    }

    fn response_cookie(response: &Response, name: &str) -> String {
        let prefix = format!("{name}=");
        let value = response
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .map(|v| v.to_str().unwrap())
            .find(|v| v.starts_with(&prefix))
            .unwrap();
        assert!(value.contains("; Secure; HttpOnly; Path=/; SameSite=Lax; Max-Age="));
        assert!(!value.contains("Domain="));
        value.split(';').next().unwrap().to_owned()
    }

    fn absent_cookie(response: &Response, name: &str) {
        assert!(
            !response
                .headers()
                .get_all(header::SET_COOKIE)
                .iter()
                .any(|v| v.to_str().unwrap().starts_with(&format!("{name}=")))
        );
    }

    fn cleared(response: &Response, name: &str) {
        assert_eq!(response_cookie(response, name), format!("{name}="));
        assert!(
            response
                .headers()
                .get_all(header::SET_COOKIE)
                .iter()
                .any(|v| v.to_str().unwrap()
                    == format!("{name}=; Secure; HttpOnly; Path=/; SameSite=Lax; Max-Age=0"))
        );
    }

    struct Begun {
        state: String,
        browser: String,
    }

    async fn begin(app: &Router) -> Begun {
        let response = send(app, local_post("/auth/slack/start", None)).await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let browser = response_cookie(&response, BROWSER_COOKIE);
        cleared(&response, STATE_COOKIE);
        absent_cookie(&response, SESSION_COOKIE);
        let location = Url::parse(response.headers()[header::LOCATION].to_str().unwrap()).unwrap();
        let state = location
            .query_pairs()
            .find(|(name, _)| name == "state")
            .unwrap()
            .1
            .into_owned();
        assert!(opaque_token(&state));
        assert_ne!(state, browser.split_once('=').unwrap().1);
        assert!(text(response).await.is_empty());
        Begun { state, browser }
    }

    async fn verify(app: &Router, begun: &Begun, code: &str) -> String {
        let response = send(
            app,
            callback_request(format!("state={}&code={code}", begun.state)),
        )
        .await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()[header::LOCATION], FINISH_PATH);
        absent_cookie(&response, BROWSER_COOKIE);
        absent_cookie(&response, SESSION_COOKIE);
        let cookie = response_cookie(&response, STATE_COOKIE);
        assert!(text(response).await.is_empty());
        cookie
    }

    async fn login(app: &Router, code: &str) -> String {
        let begun = begin(app).await;
        let state_cookie = verify(app, &begun, code).await;
        let response = send(
            app,
            local_post(
                "/auth/slack/complete",
                Some(&format!("{}; {state_cookie}", begun.browser)),
            ),
        )
        .await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let session = response_cookie(&response, SESSION_COOKIE);
        cleared(&response, BROWSER_COOKIE);
        cleared(&response, STATE_COOKIE);
        assert!(text(response).await.is_empty());
        session
    }

    fn identity(service: &LoginService, cookie: &str) -> Result<VerifiedSlackIdentity, AuthError> {
        let mut headers = HeaderMap::new();
        headers.insert(header::COOKIE, HeaderValue::from_str(cookie).unwrap());
        authenticate(service, &headers)
    }

    #[tokio::test]
    async fn get_callback_finishes_only_in_the_bound_browser_and_external_store() {
        let (_, service, fake) = fixture();
        let sessions = ExternalSessions::new();
        let app = router_with_sessions(service.clone(), sessions.clone(), ORIGIN).unwrap();
        let begun = begin(&app).await;
        let other = begin(&app).await;
        let response = send(
            &app,
            callback_get_request(&format!("st%61te={}&c%6fde=synthetic-a", begun.state)),
        )
        .await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()[header::LOCATION], FINISH_PATH);
        absent_cookie(&response, BROWSER_COOKIE);
        absent_cookie(&response, SESSION_COOKIE);
        let state_cookie = response_cookie(&response, STATE_COOKIE);
        assert!(text(response).await.is_empty());
        assert_eq!(fake.calls.load(Ordering::SeqCst), 1);
        assert!(sessions.events.lock().unwrap().is_empty());
        assert!(sessions.committed.lock().unwrap().is_empty());

        let finish = send(&app, request(Method::GET, FINISH_PATH, Body::empty())).await;
        assert_eq!(finish.status(), StatusCode::OK);
        let html = text(finish).await;
        assert!(html.contains(FINISH_SCRIPT));
        assert!(html.contains("location.replace('/#account')"));
        assert!(!html.contains(&begun.state));
        assert!(!html.contains("synthetic-a"));
        for cookies in [
            state_cookie.clone(),
            format!("{}; {state_cookie}", other.browser),
        ] {
            let response = send(&app, local_post("/auth/slack/complete", Some(&cookies))).await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            absent_cookie(&response, SESSION_COOKIE);
        }
        assert!(sessions.events.lock().unwrap().is_empty());
        let cookies = format!("{}; {state_cookie}", begun.browser);
        let response = send(&app, local_post("/auth/slack/complete", Some(&cookies))).await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let session = response_cookie(&response, SESSION_COOKIE);
        cleared(&response, BROWSER_COOKIE);
        cleared(&response, STATE_COOKIE);
        assert!(text(response).await.is_empty());
        assert_eq!(*sessions.events.lock().unwrap(), ["issue", "committed"]);
        assert_eq!(
            sessions
                .authenticate(&cookie_digest(&session))
                .await
                .unwrap()
                .principal_id,
            Uuid::from_u128(1)
        );
        assert_eq!(identity(&service, &session), Err(AuthError::Rejected));
        let replay = send(&app, local_post("/auth/slack/complete", Some(&cookies))).await;
        assert_eq!(replay.status(), StatusCode::BAD_REQUEST);
        absent_cookie(&replay, SESSION_COOKIE);
        assert_eq!(*sessions.events.lock().unwrap(), ["issue", "committed"]);
    }

    #[tokio::test]
    async fn get_and_post_callbacks_share_one_replay_boundary() {
        let (app, service, fake) = fixture();
        for first_get in [true, false] {
            let begun = begin(&app).await;
            let form = format!("state={}&code=synthetic-a", begun.state);
            let first = if first_get {
                callback_get_request(&form)
            } else {
                callback_request(form.clone())
            };
            let response = send(&app, first).await;
            assert_eq!(response.status(), StatusCode::SEE_OTHER);
            let state_cookie = response_cookie(&response, STATE_COOKIE);
            absent_cookie(&response, SESSION_COOKIE);
            for replay in [callback_get_request(&form), callback_request(form.clone())] {
                let response = send(&app, replay).await;
                assert_eq!(response.status(), StatusCode::BAD_REQUEST);
                assert!(!response.headers().contains_key(header::SET_COOKIE));
                assert!(!response.headers().contains_key(header::LOCATION));
                assert_eq!(
                    text(response).await,
                    "{\"error\":\"auth_request_rejected\"}"
                );
            }
            let cookies = format!("{}; {state_cookie}", begun.browser);
            let response = send(&app, local_post("/auth/slack/complete", Some(&cookies))).await;
            assert_eq!(response.status(), StatusCode::NO_CONTENT);
            let session = response_cookie(&response, SESSION_COOKIE);
            assert_eq!(identity(&service, &session).unwrap().user_id(), "U_A");
        }
        assert_eq!(fake.calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn get_callback_rejects_ambiguous_invalid_and_oversized_queries_before_provider() {
        let (app, _, fake) = fixture();
        let begun = begin(&app).await;
        let valid = format!("state={}&code=synthetic-a", begun.state);
        for query in [
            String::new(),
            format!("{valid}&state={}", begun.state),
            format!("{valid}&st%61te={}", begun.state),
            format!("{valid}&code=synthetic-b"),
            format!("{valid}&c%6fde=synthetic-b"),
            format!("state={}&error=denied&err%6fr=denied", begun.state),
            format!("{valid}&error=denied"),
            format!("{valid}&error_description=synthetic-private-detail"),
            format!("{valid}&browser_secret=synthetic-private-detail"),
            format!("{valid}&"),
            format!("{valid}&&unknown=value"),
            format!("state={}&code=%", begun.state),
            format!("state={}&code=%GG", begun.state),
            format!("state={}&code=%ff", begun.state),
            format!("state={}&code=%C0%AF", begun.state),
            format!("state={}&co%ffde=synthetic-a", begun.state),
            format!("state={}&code=%00", begun.state),
            format!("state={}&code=", begun.state),
            format!("state={}&code={}", begun.state, "x".repeat(4097)),
            format!("state={}", begun.state),
            "code=synthetic-a".into(),
            "x".repeat(BODY_LIMIT),
        ] {
            let response = send(&app, callback_get_request(&query)).await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            assert!(!response.headers().contains_key(header::SET_COOKIE));
            assert!(!response.headers().contains_key(header::LOCATION));
            assert_eq!(
                text(response).await,
                "{\"error\":\"auth_request_rejected\"}"
            );
        }
        let response = send(&app, callback_get_request(&"x".repeat(BODY_LIMIT + 1))).await;
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(
            text(response).await,
            "{\"error\":\"auth_request_rejected\"}"
        );
        assert_eq!(fake.calls.load(Ordering::SeqCst), 0);
        // Transport/parser failures did not burn the legitimate pending state.
        assert_eq!(
            send(&app, callback_get_request(&valid)).await.status(),
            StatusCode::SEE_OTHER
        );
        assert_eq!(fake.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn callback_rejects_mixed_body_query_and_head_without_consuming_state() {
        let (app, _, fake) = fixture();
        let begun = begin(&app).await;
        let valid = format!("state={}&code=synthetic-a", begun.state);
        for body in ["x".to_owned(), valid.clone(), "x".repeat(BODY_LIMIT + 1)] {
            let expected = if body.len() > BODY_LIMIT {
                StatusCode::PAYLOAD_TOO_LARGE
            } else {
                StatusCode::BAD_REQUEST
            };
            let stream = Full::new(Bytes::from(body)).map_frame(|frame| frame);
            assert_eq!(stream.size_hint().upper(), None);
            let mut req = callback_get_request(&valid);
            *req.body_mut() = Body::new(stream);
            req.headers_mut()
                .insert(header::CONTENT_LENGTH, HeaderValue::from_static("0"));
            let response = send(&app, req).await;
            assert_eq!(response.status(), expected);
            assert!(!response.headers().contains_key(header::SET_COOKIE));
        }
        for query in ["", valid.as_str(), "unknown=synthetic-private-detail"] {
            let mut req = callback_request(valid.clone());
            *req.uri_mut() = format!("{CALLBACK_PATH}?{query}").parse().unwrap();
            let response = send(&app, req).await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            assert!(!response.headers().contains_key(header::SET_COOKIE));
        }
        for path in [
            CALLBACK_PATH.to_owned(),
            format!("{CALLBACK_PATH}?{valid}"),
            format!("{CALLBACK_PATH}?{}", "x".repeat(BODY_LIMIT + 1)),
        ] {
            let response = send(
                &app,
                request(Method::HEAD, &path, "x".repeat(BODY_LIMIT + 1)),
            )
            .await;
            assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
            assert!(!response.headers().contains_key(header::SET_COOKIE));
            assert!(!response.headers().contains_key(header::LOCATION));
        }
        assert_eq!(fake.calls.load(Ordering::SeqCst), 0);
        verify(&app, &begun, "synthetic-a").await;
        assert_eq!(fake.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn get_callback_navigation_metadata_is_optional_but_strict_when_present() {
        let (app, _, fake) = fixture();
        let begun = begin(&app).await;
        let valid = format!("state={}&code=synthetic-a", begun.state);
        for (name, value) in [
            ("origin", "null"),
            ("origin", "http://provider.synthetic.invalid"),
            ("origin", "https://provider.synthetic.invalid/"),
            ("origin", "https://provider.synthetic.invalid/path"),
            ("origin", "https://a.invalid https://b.invalid"),
            ("sec-fetch-mode", "cors"),
            ("sec-fetch-mode", "no-cors"),
            ("sec-fetch-dest", "iframe"),
            ("sec-fetch-dest", "empty"),
            ("sec-fetch-site", "unknown"),
            ("sec-fetch-site", "cross-site, same-origin"),
        ] {
            let mut req = callback_get_request(&valid);
            req.headers_mut()
                .insert(name, HeaderValue::from_static(value));
            let response = send(&app, req).await;
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
            assert!(!response.headers().contains_key(header::SET_COOKIE));
        }
        for (name, value) in [
            ("origin", "https://provider.synthetic.invalid"),
            ("sec-fetch-site", "cross-site"),
            ("sec-fetch-mode", "navigate"),
            ("sec-fetch-dest", "document"),
        ] {
            let mut req = callback_get_request(&valid);
            req.headers_mut()
                .insert(name, HeaderValue::from_static(value));
            req.headers_mut()
                .append(name, HeaderValue::from_static(value));
            assert_eq!(send(&app, req).await.status(), StatusCode::FORBIDDEN);
        }
        assert_eq!(fake.calls.load(Ordering::SeqCst), 0);
        // No metadata is also supported, as with older clients/proxy forwarding.
        let req = request(
            Method::GET,
            &format!("{CALLBACK_PATH}?{valid}"),
            Body::empty(),
        );
        assert_eq!(send(&app, req).await.status(), StatusCode::SEE_OTHER);
        for site in ["cross-site", "same-site", "same-origin", "none"] {
            let begun = begin(&app).await;
            let mut req = callback_get_request(&format!("state={}&code=synthetic-a", begun.state));
            req.headers_mut().insert(
                header::ORIGIN,
                HeaderValue::from_static("https://provider.synthetic.invalid"),
            );
            req.headers_mut()
                .insert("sec-fetch-site", HeaderValue::from_static(site));
            assert_eq!(send(&app, req).await.status(), StatusCode::SEE_OTHER);
        }
        assert_eq!(fake.calls.load(Ordering::SeqCst), 5);
    }

    #[tokio::test]
    async fn get_provider_error_is_redacted_consumes_state_and_never_calls_provider() {
        let (app, _, fake) = fixture();
        let begun = begin(&app).await;
        let response = send(
            &app,
            callback_get_request(&format!(
                "state={}&error=synthetic-private-detail",
                begun.state
            )),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(!response.headers().contains_key(header::SET_COOKIE));
        assert!(!response.headers().contains_key(header::LOCATION));
        assert_eq!(
            text(response).await,
            "{\"error\":\"auth_request_rejected\"}"
        );
        let form = format!("state={}&code=synthetic-a", begun.state);
        for replay in [callback_get_request(&form), callback_request(form.clone())] {
            assert_eq!(send(&app, replay).await.status(), StatusCode::BAD_REQUEST);
        }
        assert_eq!(fake.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn queries_remain_forbidden_on_every_other_auth_route() {
        let (app, _, fake) = fixture();
        for path in [
            "/auth/slack/config",
            "/auth/slack/start",
            FINISH_PATH,
            "/auth/slack/complete",
            "/auth/slack/logout",
        ] {
            for method in [Method::GET, Method::POST] {
                for query in ["", "code=synthetic-private-detail"] {
                    let req = request(method.clone(), &format!("{path}?{query}"), Body::empty());
                    let response = send(&app, req).await;
                    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
                    assert!(!response.headers().contains_key(header::SET_COOKIE));
                    assert_eq!(
                        text(response).await,
                        "{\"error\":\"auth_request_rejected\"}"
                    );
                }
            }
        }
        assert_eq!(fake.calls.load(Ordering::SeqCst), 0);
        assert!(fake.nonces.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn external_issue_requires_browser_proof_consumes_before_await_and_waits_for_commit() {
        let (app, service, sessions) = external_fixture();
        let begun = begin(&app).await;
        let pending = format!("{}; {STATE_COOKIE}={}", begun.browser, begun.state);
        let response = send(&app, local_post("/auth/slack/complete", Some(&pending))).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        absent_cookie(&response, SESSION_COOKIE);
        let state_cookie = verify(&app, &begun, "synthetic-a").await;
        let other = begin(&app).await;
        for cookie in [
            state_cookie.clone(),
            format!("{}; {state_cookie}", other.browser),
        ] {
            let response = send(&app, local_post("/auth/slack/complete", Some(&cookie))).await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            absent_cookie(&response, SESSION_COOKIE);
        }
        assert!(sessions.events.lock().unwrap().is_empty());
        sessions.hold_issue.store(true, Ordering::SeqCst);
        let cookies = format!("{}; {state_cookie}", begun.browser);
        let req = local_post("/auth/slack/complete", Some(&cookies));
        let worker = app.clone();
        let task = tokio::spawn(async move { send(&worker, req).await });
        sessions.entered.acquire().await.unwrap().forget();
        assert!(!task.is_finished());
        assert!(sessions.committed.lock().unwrap().is_empty());
        assert_eq!(*sessions.events.lock().unwrap(), ["issue"]);
        let replay = send(&app, local_post("/auth/slack/complete", Some(&cookies))).await;
        assert_eq!(replay.status(), StatusCode::BAD_REQUEST);
        absent_cookie(&replay, SESSION_COOKIE);
        sessions.release.add_permits(1);
        let response = task.await.unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let cookie = response_cookie(&response, SESSION_COOKIE);
        assert!(
            response
                .headers()
                .get_all(header::SET_COOKIE)
                .iter()
                .any(|value| {
                    let value = value.to_str().unwrap();
                    value.starts_with(SESSION_COOKIE) && value.ends_with("Max-Age=60")
                })
        );
        cleared(&response, BROWSER_COOKIE);
        cleared(&response, STATE_COOKIE);
        assert!(text(response).await.is_empty());
        assert_eq!(*sessions.events.lock().unwrap(), ["issue", "committed"]);
        assert_eq!(
            *sessions.requested_ttls.lock().unwrap(),
            [Duration::from_secs(3600)]
        );
        assert_eq!(
            sessions
                .authenticate(&cookie_digest(&cookie))
                .await
                .unwrap()
                .principal_id,
            Uuid::from_u128(1)
        );
        assert_eq!(identity(&service, &cookie), Err(AuthError::Rejected));
    }

    #[tokio::test]
    async fn external_commit_failure_has_no_cookie_or_memory_session_and_cannot_retry() {
        let (app, service, sessions) = external_fixture();
        sessions.fail_issue.store(true, Ordering::SeqCst);
        let begun = begin(&app).await;
        let state_cookie = verify(&app, &begun, "synthetic-a").await;
        let cookies = format!("{}; {state_cookie}", begun.browser);
        let response = send(&app, local_post("/auth/slack/complete", Some(&cookies))).await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(!response.headers().contains_key(header::SET_COOKIE));
        assert_eq!(text(response).await, "{\"error\":\"auth_unavailable\"}");
        assert!(sessions.committed.lock().unwrap().is_empty());
        sessions.fail_issue.store(false, Ordering::SeqCst);
        let replay = send(&app, local_post("/auth/slack/complete", Some(&cookies))).await;
        assert_eq!(replay.status(), StatusCode::BAD_REQUEST);
        assert!(!replay.headers().contains_key(header::SET_COOKIE));
        assert_eq!(*sessions.events.lock().unwrap(), ["issue", "commit_failed"]);
        assert_eq!(
            service
                .complete(&begun.state, begun.browser.split_once('=').unwrap().1)
                .unwrap_err(),
            AuthError::Rejected
        );
    }

    #[tokio::test]
    async fn cancelled_external_issue_cannot_reuse_browser_flow() {
        let (app, _, sessions) = external_fixture();
        sessions.hold_issue.store(true, Ordering::SeqCst);
        let begun = begin(&app).await;
        let state_cookie = verify(&app, &begun, "synthetic-a").await;
        let cookies = format!("{}; {state_cookie}", begun.browser);
        let req = local_post("/auth/slack/complete", Some(&cookies));
        let worker = app.clone();
        let task = tokio::spawn(async move { send(&worker, req).await });
        sessions.entered.acquire().await.unwrap().forget();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        sessions.hold_issue.store(false, Ordering::SeqCst);
        let replay = send(&app, local_post("/auth/slack/complete", Some(&cookies))).await;
        assert_eq!(replay.status(), StatusCode::BAD_REQUEST);
        assert!(!replay.headers().contains_key(header::SET_COOKIE));
        assert_eq!(*sessions.events.lock().unwrap(), ["issue"]);
        assert!(sessions.committed.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn external_logout_uses_the_same_authority_and_only_clears_after_success() {
        let (app, service, sessions) = external_fixture();
        let memory_start = service.begin().unwrap();
        service
            .callback(memory_start.state(), "synthetic-a")
            .await
            .unwrap();
        let memory = service
            .complete(memory_start.state(), memory_start.browser_secret())
            .unwrap();
        let a = login(&app, "synthetic-a").await;
        let b = login(&app, "synthetic-b").await;
        let digest_a = cookie_digest(&a);
        let digest_b = cookie_digest(&b);
        sessions.fail_logout.store(true, Ordering::SeqCst);
        let response = send(&app, local_post("/auth/slack/logout", Some(&a))).await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(!response.headers().contains_key(header::SET_COOKIE));
        assert!(sessions.authenticate(&digest_a).await.is_ok());
        assert!(sessions.authenticate(&digest_b).await.is_ok());
        sessions.fail_logout.store(false, Ordering::SeqCst);
        let response = send(&app, local_post("/auth/slack/logout", Some(&a))).await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        for name in [BROWSER_COOKIE, STATE_COOKIE, SESSION_COOKIE] {
            cleared(&response, name);
        }
        assert_eq!(
            sessions.authenticate(&digest_a).await,
            Err(AuthError::Rejected)
        );
        assert_eq!(
            sessions.authenticate(&digest_b).await.unwrap().principal_id,
            Uuid::from_u128(2)
        );
        assert!(service.authenticate(memory.secret()).is_ok());
        assert_eq!(
            *sessions.logout_digests.lock().unwrap(),
            [digest_a, digest_a]
        );
        // Even a genuine M1 token sent to this router is handled by the external
        // authority, never by a fallback to the service's memory session map.
        let memory_cookie = format!("{SESSION_COOKIE}={}", memory.secret());
        assert_eq!(
            send(&app, local_post("/auth/slack/logout", Some(&memory_cookie)))
                .await
                .status(),
            StatusCode::NO_CONTENT
        );
        assert!(service.authenticate(memory.secret()).is_ok());
        assert_eq!(
            send(&app, local_post("/auth/slack/logout", None))
                .await
                .status(),
            StatusCode::NO_CONTENT
        );
        assert_eq!(sessions.logout_digests.lock().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn external_issue_and_logout_waits_are_bounded_and_fail_closed() {
        let (app, _, sessions) = external_fixture();
        let existing = login(&app, "synthetic-a").await;
        let digest = cookie_digest(&existing);
        let begun = begin(&app).await;
        let state_cookie = verify(&app, &begun, "synthetic-b").await;
        let cookies = format!("{}; {state_cookie}", begun.browser);
        sessions.hold_issue.store(true, Ordering::SeqCst);
        sessions.hold_logout.store(true, Ordering::SeqCst);
        let (issue, logout) =
            tokio::time::timeout(SESSION_STORE_TIMEOUT + Duration::from_secs(2), async {
                tokio::join!(
                    send(&app, local_post("/auth/slack/complete", Some(&cookies))),
                    send(&app, local_post("/auth/slack/logout", Some(&existing)))
                )
            })
            .await
            .unwrap();
        for response in [issue, logout] {
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert!(!response.headers().contains_key(header::SET_COOKIE));
        }
        assert!(sessions.authenticate(&digest).await.is_ok());
        assert_eq!(sessions.committed.lock().unwrap().len(), 1);
        let replay = send(&app, local_post("/auth/slack/complete", Some(&cookies))).await;
        assert_eq!(replay.status(), StatusCode::BAD_REQUEST);
        absent_cookie(&replay, SESSION_COOKIE);
        assert_eq!(
            *sessions.events.lock().unwrap(),
            ["issue", "committed", "issue"]
        );
    }

    #[tokio::test]
    async fn external_mode_preserves_empty_body_method_and_same_origin_boundaries() {
        let (app, _, sessions) = external_fixture();
        let begun = begin(&app).await;
        let state_cookie = verify(&app, &begun, "synthetic-a").await;
        let cookies = format!("{}; {state_cookie}", begun.browser);
        for path in [
            "/auth/slack/start",
            "/auth/slack/complete",
            "/auth/slack/logout",
        ] {
            let mut no_origin = local_post(path, Some(&cookies));
            no_origin.headers_mut().remove(header::ORIGIN);
            let mut wrong_origin = local_post(path, Some(&cookies));
            wrong_origin
                .headers_mut()
                .insert(header::ORIGIN, HeaderValue::from_static("null"));
            let mut duplicate_origin = local_post(path, Some(&cookies));
            duplicate_origin
                .headers_mut()
                .append(header::ORIGIN, HeaderValue::from_static(ORIGIN));
            let mut cross_site = local_post(path, Some(&cookies));
            cross_site
                .headers_mut()
                .insert("sec-fetch-site", HeaderValue::from_static("cross-site"));
            let mut body = local_post(path, Some(&cookies));
            *body.body_mut() = Body::from("{}");
            for (req, expected) in [
                (no_origin, StatusCode::FORBIDDEN),
                (wrong_origin, StatusCode::FORBIDDEN),
                (duplicate_origin, StatusCode::FORBIDDEN),
                (cross_site, StatusCode::FORBIDDEN),
                (body, StatusCode::BAD_REQUEST),
                (
                    request(Method::GET, path, Body::empty()),
                    StatusCode::METHOD_NOT_ALLOWED,
                ),
            ] {
                let response = send(&app, req).await;
                assert_eq!(response.status(), expected);
                assert!(!response.headers().contains_key(header::SET_COOKIE));
            }
        }
        assert!(sessions.events.lock().unwrap().is_empty());
        assert!(sessions.logout_digests.lock().unwrap().is_empty());
        assert_eq!(
            send(&app, local_post("/auth/slack/complete", Some(&cookies)))
                .await
                .status(),
            StatusCode::NO_CONTENT
        );
    }

    #[tokio::test]
    async fn external_sessions_survive_expired_proof_and_login_service_restart() {
        let sessions = ExternalSessions::new();
        let cfg = LoginConfig {
            allowed_identities: [("T_SYN".into(), "U_A".into())].into(),
            transaction_ttl: Duration::from_secs(1),
            ..LoginConfig::default()
        };
        let service = Arc::new(LoginService::new(Arc::new(Fake::default()), cfg).unwrap());
        let app = router_with_sessions(service.clone(), sessions.clone(), ORIGIN).unwrap();
        let session = login(&app, "synthetic-a").await;
        let digest = cookie_digest(&session);
        let principal = sessions.authenticate(&digest).await.unwrap();
        let begun = begin(&app).await;
        let state_cookie = verify(&app, &begun, "synthetic-a").await;
        let expired = format!("{}; {state_cookie}", begun.browser);
        tokio::time::sleep(Duration::from_secs(1)).await;
        let response = send(&app, local_post("/auth/slack/complete", Some(&expired))).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        absent_cookie(&response, SESSION_COOKIE);
        assert_eq!(sessions.authenticate(&digest).await.unwrap(), principal);
        let pending = begin(&app).await;
        let pending_state = verify(&app, &pending, "synthetic-a").await;
        let pending = format!("{}; {pending_state}", pending.browser);
        drop(app);
        drop(service);
        let (_, restarted, _) = fixture();
        let app = router_with_sessions(restarted.clone(), sessions.clone(), ORIGIN).unwrap();
        for proof in [expired, pending] {
            let response = send(&app, local_post("/auth/slack/complete", Some(&proof))).await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            absent_cookie(&response, SESSION_COOKIE);
        }
        assert_eq!(sessions.authenticate(&digest).await.unwrap(), principal);
        assert_eq!(identity(&restarted, &session), Err(AuthError::Rejected));
        assert_eq!(*sessions.events.lock().unwrap(), ["issue", "committed"]);
        let response = send(&app, local_post("/auth/slack/logout", Some(&session))).await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            sessions.authenticate(&digest).await,
            Err(AuthError::Rejected)
        );
    }

    #[test]
    fn session_digest_helper_requires_one_unambiguous_strict_session_cookie() {
        let token = "a".repeat(64);
        let valid = format!("{SESSION_COOKIE}={token}");
        let mut headers = HeaderMap::new();
        assert_eq!(session_cookie_digest(&headers), Err(AuthError::Rejected));
        for cookie in [
            format!("{STATE_COOKIE}={token}"),
            format!("{SESSION_COOKIE}={}", "A".repeat(64)),
            format!("{SESSION_COOKIE}={}", "a".repeat(63)),
            format!("{valid}; {valid}"),
            format!("{valid}; broken"),
            format!("{valid}; {BROWSER_COOKIE}=bad"),
            format!("{valid}; ordinary={}", "x".repeat(COOKIE_LIMIT)),
        ] {
            headers.insert(header::COOKIE, HeaderValue::from_str(&cookie).unwrap());
            assert_eq!(session_cookie_digest(&headers), Err(AuthError::Rejected));
        }
        headers.insert(
            header::COOKIE,
            HeaderValue::from_str(&format!("ordinary=ok; {valid}")).unwrap(),
        );
        assert_eq!(
            session_cookie_digest(&headers).unwrap(),
            session_digest(&token).unwrap()
        );
        headers.append(header::COOKIE, HeaderValue::from_str(&valid).unwrap());
        assert_eq!(session_cookie_digest(&headers), Err(AuthError::Rejected));
    }

    #[test]
    fn strict_configured_origin() {
        let (_, service, _) = fixture();
        for origin in [
            ORIGIN.to_owned(),
            format!("{ORIGIN}/"),
            format!("{ORIGIN}:8443"),
        ] {
            assert!(router(service.clone(), &origin).is_ok());
        }
        for origin in [
            "http://archive.synthetic.invalid",
            "https://user@archive.synthetic.invalid",
            "https://@archive.synthetic.invalid",
            "https://archive.synthetic.invalid/path",
            "https://archive.synthetic.invalid/?query",
            "https://archive.synthetic.invalid/#fragment",
            "https://archive.synthetic.invalid/..",
            "https://archive.synthetic.invalid:443",
            " https://archive.synthetic.invalid",
            "https://archive.synthetic.invalid\\",
            "https:///archive.synthetic.invalid",
            "null",
        ] {
            assert!(matches!(
                router(service.clone(), origin),
                Err(AuthError::Configuration)
            ));
        }
    }

    #[tokio::test]
    async fn full_cookie_less_form_post_finish_completion_and_logout() {
        let (app, service, _) = fixture();
        let begun = begin(&app).await;
        let state_cookie = verify(&app, &begun, "synthetic-a").await;
        let finish = send(&app, request(Method::GET, FINISH_PATH, Body::empty())).await;
        assert_eq!(finish.status(), StatusCode::OK);
        let hash = STANDARD.encode(Sha256::digest(FINISH_SCRIPT.as_bytes()));
        assert!(
            finish.headers()["content-security-policy"]
                .to_str()
                .unwrap()
                .contains(&format!("'sha256-{hash}'"))
        );
        assert!(!finish.headers().contains_key(header::SET_COOKIE));
        let html = text(finish).await;
        assert!(html.contains(FINISH_SCRIPT));
        assert!(html.contains("location.replace('/#account')"));
        assert!(!html.contains(&begun.state));
        assert!(!html.contains(begun.browser.split_once('=').unwrap().1));
        assert!(!html.contains("document.cookie"));
        assert!(!html.contains("localStorage"));
        let cookies = format!("{}; {state_cookie}", begun.browser);
        let complete = send(&app, local_post("/auth/slack/complete", Some(&cookies))).await;
        assert_eq!(complete.status(), StatusCode::NO_CONTENT);
        let session = response_cookie(&complete, SESSION_COOKIE);
        cleared(&complete, BROWSER_COOKIE);
        cleared(&complete, STATE_COOKIE);
        assert!(text(complete).await.is_empty());
        assert_eq!(identity(&service, &session).unwrap().user_id(), "U_A");
        let logout = send(&app, local_post("/auth/slack/logout", Some(&session))).await;
        assert_eq!(logout.status(), StatusCode::NO_CONTENT);
        for name in [BROWSER_COOKIE, STATE_COOKIE, SESSION_COOKIE] {
            cleared(&logout, name);
        }
        assert!(text(logout).await.is_empty());
        assert_eq!(identity(&service, &session), Err(AuthError::Rejected));
    }

    #[tokio::test]
    async fn separate_browsers_state_theft_and_session_isolation() {
        let (app, service, _) = fixture();
        let a = begin(&app).await;
        let b = begin(&app).await;
        let state_a = verify(&app, &a, "synthetic-a").await;
        // Knowing the verified state, even with another genuine browser cookie,
        // does not prove possession of the initiating browser's secret.
        for cookie in [state_a.clone(), format!("{}; {state_a}", b.browser)] {
            let response = send(&app, local_post("/auth/slack/complete", Some(&cookie))).await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            absent_cookie(&response, SESSION_COOKIE);
        }
        let pending = format!("{}; {STATE_COOKIE}={}", b.browser, b.state);
        assert_eq!(
            send(&app, local_post("/auth/slack/complete", Some(&pending)))
                .await
                .status(),
            StatusCode::BAD_REQUEST
        );
        let response = send(
            &app,
            local_post(
                "/auth/slack/complete",
                Some(&format!("{}; {state_a}", a.browser)),
            ),
        )
        .await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let session_a = response_cookie(&response, SESSION_COOKIE);
        let state_b = verify(&app, &b, "synthetic-b").await;
        let response = send(
            &app,
            local_post(
                "/auth/slack/complete",
                Some(&format!("{}; {state_b}", b.browser)),
            ),
        )
        .await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let session_b = response_cookie(&response, SESSION_COOKIE);
        assert_ne!(session_a, session_b);
        assert_eq!(identity(&service, &session_a).unwrap().user_id(), "U_A");
        assert_eq!(identity(&service, &session_b).unwrap().user_id(), "U_B");
        send(&app, local_post("/auth/slack/logout", Some(&session_a))).await;
        assert_eq!(identity(&service, &session_a), Err(AuthError::Rejected));
        assert_eq!(identity(&service, &session_b).unwrap().user_id(), "U_B");
        service.revoke("T_SYN", "U_B").unwrap();
        assert_eq!(identity(&service, &session_b), Err(AuthError::Rejected));
    }

    #[tokio::test]
    async fn callback_and_completion_are_one_time() {
        let (app, _, fake) = fixture();
        let begun = begin(&app).await;
        let state_cookie = verify(&app, &begun, "synthetic-a").await;
        let response = send(
            &app,
            callback_request(format!("state={}&code=synthetic-a", begun.state)),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(!response.headers().contains_key(header::SET_COOKIE));
        let cookies = format!("{}; {state_cookie}", begun.browser);
        assert_eq!(
            send(&app, local_post("/auth/slack/complete", Some(&cookies)))
                .await
                .status(),
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            send(&app, local_post("/auth/slack/complete", Some(&cookies)))
                .await
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(fake.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn all_mutating_local_routes_require_unambiguous_exact_origin() {
        let (app, _, _) = fixture();
        for path in [
            "/auth/slack/start",
            "/auth/slack/complete",
            "/auth/slack/logout",
        ] {
            for origin in [
                None,
                Some("null"),
                Some("https://attacker.synthetic.invalid"),
                Some("https://archive.synthetic.invalid/"),
                Some("https://archive.synthetic.invalid https://attacker.synthetic.invalid"),
            ] {
                let mut req = request(Method::POST, path, Body::empty());
                if let Some(origin) = origin {
                    req.headers_mut()
                        .insert(header::ORIGIN, HeaderValue::from_static(origin));
                }
                let response = send(&app, req).await;
                assert_eq!(response.status(), StatusCode::FORBIDDEN);
                assert!(!response.headers().contains_key(header::SET_COOKIE));
            }
            let mut duplicate = local_post(path, None);
            duplicate
                .headers_mut()
                .append(header::ORIGIN, HeaderValue::from_static(ORIGIN));
            assert_eq!(send(&app, duplicate).await.status(), StatusCode::FORBIDDEN);
            for site in ["cross-site", "same-site", "none", "same-origin, cross-site"] {
                let mut req = local_post(path, None);
                req.headers_mut()
                    .insert("sec-fetch-site", HeaderValue::from_static(site));
                assert_eq!(send(&app, req).await.status(), StatusCode::FORBIDDEN);
            }
            let mut duplicate = local_post(path, None);
            duplicate
                .headers_mut()
                .append("sec-fetch-site", HeaderValue::from_static("same-origin"));
            assert_eq!(send(&app, duplicate).await.status(), StatusCode::FORBIDDEN);
        }
        let mut no_metadata = local_post("/auth/slack/start", None);
        no_metadata.headers_mut().remove("sec-fetch-site");
        assert_eq!(
            send(&app, no_metadata).await.status(),
            StatusCode::SEE_OTHER
        );
    }

    #[tokio::test]
    async fn callback_fields_are_strict_bounded_and_not_browser_proof() {
        let (app, _, fake) = fixture();
        let begun = begin(&app).await;
        let valid = format!("state={}&code=synthetic-a", begun.state);
        for body in [
            format!("{valid}&state={}", begun.state),
            format!("{valid}&st%61te={}", begun.state),
            format!("{valid}&code=synthetic-b"),
            format!("{valid}&error=denied"),
            format!("{valid}&unknown=value"),
            format!("{valid}&browser_secret={}", begun.browser),
            format!("{valid}&"),
            format!("state={}&code=%", begun.state),
            format!("state={}&code=%ff", begun.state),
            format!("state={}&code=%00", begun.state),
            format!("state={}&code={}", begun.state, "x".repeat(4097)),
            format!("state={}", begun.state),
            "code=synthetic-a".into(),
        ] {
            let response = send(&app, callback_request(body)).await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            assert!(!response.headers().contains_key(header::SET_COOKIE));
        }
        assert_eq!(fake.calls.load(Ordering::SeqCst), 0);
        let mut no_type = callback_request(valid.clone());
        no_type.headers_mut().remove(header::CONTENT_TYPE);
        assert_eq!(
            send(&app, no_type).await.status(),
            StatusCode::UNSUPPORTED_MEDIA_TYPE
        );
        let mut duplicate_type = callback_request(valid.clone());
        duplicate_type.headers_mut().append(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/x-www-form-urlencoded"),
        );
        assert_eq!(
            send(&app, duplicate_type).await.status(),
            StatusCode::UNSUPPORTED_MEDIA_TYPE
        );
        let mut valid_charset = callback_request(valid);
        valid_charset.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/x-www-form-urlencoded; charset=UTF-8"),
        );
        assert_eq!(
            send(&app, valid_charset).await.status(),
            StatusCode::SEE_OTHER
        );
        assert_eq!(fake.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn provider_denial_and_failure_redact_and_consume_state() {
        let (app, _, fake) = fixture();
        for (field, status, message) in [
            (
                "code=synthetic-denied",
                StatusCode::BAD_REQUEST,
                "auth_request_rejected",
            ),
            (
                "code=synthetic-unavailable",
                StatusCode::SERVICE_UNAVAILABLE,
                "auth_unavailable",
            ),
            (
                "error=synthetic-private-detail",
                StatusCode::BAD_REQUEST,
                "auth_request_rejected",
            ),
        ] {
            let begun = begin(&app).await;
            let response = send(
                &app,
                callback_request(format!("state={}&{field}", begun.state)),
            )
            .await;
            assert_eq!(response.status(), status);
            assert!(!response.headers().contains_key(header::LOCATION));
            assert!(!response.headers().contains_key(header::SET_COOKIE));
            assert_eq!(text(response).await, format!("{{\"error\":\"{message}\"}}"));
            let replay = send(
                &app,
                callback_request(format!("state={}&code=synthetic-a", begun.state)),
            )
            .await;
            assert_eq!(replay.status(), StatusCode::BAD_REQUEST);
        }
        assert_eq!(fake.calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn body_limit_counts_unknown_length_streams_not_claimed_length() {
        let (app, _, fake) = fixture();
        for claimed_length in [None, Some("1")] {
            // map_frame removes the exact size hint: limit enforcement must poll
            // the body frames rather than relying on Content-Length/size hints.
            let stream =
                Full::new(Bytes::from(vec![b'x'; BODY_LIMIT + 1])).map_frame(|frame| frame);
            assert_eq!(stream.size_hint().upper(), None);
            let mut req = callback_request(String::new());
            *req.body_mut() = Body::new(stream);
            if let Some(length) = claimed_length {
                req.headers_mut()
                    .insert(header::CONTENT_LENGTH, HeaderValue::from_static(length));
            }
            let response = send(&app, req).await;
            assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
            assert_eq!(
                text(response).await,
                "{\"error\":\"auth_request_rejected\"}"
            );
        }
        // The exact boundary is admitted to form validation, not rejected as 413.
        let response = send(&app, callback_request("x".repeat(BODY_LIMIT))).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let mut req = local_post("/auth/slack/start", None);
        *req.body_mut() = Body::from(vec![b'x'; BODY_LIMIT + 1]);
        assert_eq!(
            send(&app, req).await.status(),
            StatusCode::PAYLOAD_TOO_LARGE
        );
        assert_eq!(fake.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn cookies_reject_duplicates_malformed_and_oversized_headers() {
        let (app, _, _) = fixture();
        let token = "a".repeat(64);
        for name in [BROWSER_COOKIE, STATE_COOKIE, SESSION_COOKIE] {
            let duplicate = format!("{name}={token}; {name}={token}");
            assert_eq!(
                send(&app, local_post("/auth/slack/start", Some(&duplicate)))
                    .await
                    .status(),
                StatusCode::BAD_REQUEST
            );
            let mut req = local_post("/auth/slack/start", Some(&format!("{name}={token}")));
            req.headers_mut().append(
                header::COOKIE,
                HeaderValue::from_str(&format!("{name}={token}")).unwrap(),
            );
            assert_eq!(send(&app, req).await.status(), StatusCode::BAD_REQUEST);
            for value in [
                "".into(),
                "A".repeat(64),
                "a".repeat(63),
                "\"quoted\"".into(),
            ] {
                assert_eq!(
                    send(
                        &app,
                        local_post("/auth/slack/start", Some(&format!("{name}={value}")))
                    )
                    .await
                    .status(),
                    StatusCode::BAD_REQUEST
                );
            }
        }
        for cookie in [
            "broken",
            "=value",
            "bad name=value",
            "ordinary=has space",
            "ordinary=\"quoted\"",
            "ordinary=ok;",
        ] {
            assert_eq!(
                send(&app, local_post("/auth/slack/start", Some(cookie)))
                    .await
                    .status(),
                StatusCode::BAD_REQUEST
            );
        }
        let oversized = format!("ordinary={}", "x".repeat(COOKIE_LIMIT));
        assert_eq!(
            send(&app, local_post("/auth/slack/start", Some(&oversized)))
                .await
                .status(),
            StatusCode::BAD_REQUEST
        );
        let half = format!("ordinary={}", "x".repeat(COOKIE_LIMIT / 2));
        let mut req = local_post("/auth/slack/start", Some(&half));
        req.headers_mut()
            .append(header::COOKIE, HeaderValue::from_str(&half).unwrap());
        assert_eq!(send(&app, req).await.status(), StatusCode::BAD_REQUEST);
        let exact = format!("ordinary={}", "x".repeat(COOKIE_LIMIT - "ordinary=".len()));
        assert_eq!(
            send(&app, local_post("/auth/slack/start", Some(&exact)))
                .await
                .status(),
            StatusCode::SEE_OTHER
        );
    }

    #[tokio::test]
    async fn no_query_json_proof_or_forwarded_identity_and_fixed_route_errors() {
        let (app, service, _) = fixture();
        let begun = begin(&app).await;
        let state_cookie = verify(&app, &begun, "synthetic-a").await;
        let mut req = local_post("/auth/slack/complete", Some(&state_cookie));
        req.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        *req.body_mut() = Body::from(format!(
            "{{\"state\":\"{}\",\"browser_secret\":\"{}\"}}",
            begun.state,
            begun.browser.split_once('=').unwrap().1
        ));
        assert_eq!(send(&app, req).await.status(), StatusCode::BAD_REQUEST);
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer synthetic-owner"),
        );
        headers.insert("x-user-id", HeaderValue::from_static("U_A"));
        headers.insert(
            "cf-access-authenticated-user-email",
            HeaderValue::from_static("synthetic@example.invalid"),
        );
        assert_eq!(authenticate(&service, &headers), Err(AuthError::Rejected));
        for (method, path, expected) in [
            (
                Method::GET,
                "/auth/slack/start",
                StatusCode::METHOD_NOT_ALLOWED,
            ),
            (
                Method::GET,
                "/auth/slack/complete",
                StatusCode::METHOD_NOT_ALLOWED,
            ),
            (Method::GET, CALLBACK_PATH, StatusCode::BAD_REQUEST),
            (
                Method::GET,
                "/auth/slack/logout",
                StatusCode::METHOD_NOT_ALLOWED,
            ),
            (Method::GET, "/api/v1/me", StatusCode::NOT_FOUND),
            (Method::GET, "/unknown", StatusCode::NOT_FOUND),
            (
                Method::GET,
                "/auth/slack/finish?state=synthetic-private-detail",
                StatusCode::BAD_REQUEST,
            ),
            (
                Method::POST,
                "/auth/slack/callback?code=synthetic-private-detail",
                StatusCode::BAD_REQUEST,
            ),
        ] {
            let response = send(&app, request(method, path, Body::empty())).await;
            assert_eq!(response.status(), expected);
            assert_eq!(
                text(response).await,
                "{\"error\":\"auth_request_rejected\"}"
            );
        }
    }

    #[tokio::test]
    async fn config_uses_server_origin_and_authentication_ignores_spoof_headers() {
        let (app, service, _) = fixture();
        let mut req = request(Method::GET, "/auth/slack/config", Body::empty());
        req.headers_mut().insert(
            header::HOST,
            HeaderValue::from_static("attacker.synthetic.invalid"),
        );
        req.headers_mut().insert(
            "x-forwarded-host",
            HeaderValue::from_static("attacker.synthetic.invalid"),
        );
        req.headers_mut().insert(
            "forwarded",
            HeaderValue::from_static("host=attacker.synthetic.invalid;proto=http"),
        );
        let response = send(&app, req).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(!response.headers().contains_key(header::SET_COOKIE));
        let body: serde_json::Value = serde_json::from_str(&text(response).await).unwrap();
        assert_eq!(body["callback_url"], format!("{ORIGIN}{CALLBACK_PATH}"));
        assert_eq!(body["completion"], "http_only_cookie");
        let session = login(&app, "synthetic-a").await;
        let mut headers = HeaderMap::new();
        headers.insert(header::COOKIE, HeaderValue::from_str(&session).unwrap());
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer synthetic-owner"),
        );
        headers.insert("x-user-id", HeaderValue::from_static("U_B"));
        assert_eq!(authenticate(&service, &headers).unwrap().user_id(), "U_A");
        headers.append(header::COOKIE, HeaderValue::from_str(&session).unwrap());
        assert_eq!(authenticate(&service, &headers), Err(AuthError::Rejected));
    }
}
