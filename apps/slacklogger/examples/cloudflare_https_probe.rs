//! Synthetic edge-wire probe only: no Slack, OIDC, database, or application sessions.
//! See docs/cloudflare-https-probe.md. Never install with automatic restart.

use axum::{
    Router,
    body::{Body, to_bytes},
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::Response,
    serve::Listener,
};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, OpenOptions},
    future::{Future, IntoFuture},
    io::{self, Read},
    net::SocketAddr,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Component, Path},
    pin::Pin,
    process::ExitCode,
    sync::Arc,
    task::{Context, Poll},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::{TcpListener, TcpStream},
    sync::{OwnedSemaphorePermit, Semaphore},
    time::{Instant, Sleep, sleep_until, timeout},
};

const ORIGIN: &str = "https://slacklogger.team-logbook.workers.dev";
const PROOF_COOKIE: &str = "__Host-slacklogger-probe";
const MARKER: &str = "cloudflare-https-wire-v1";
const MAX_LIFETIME: u64 = 180;
const MAX_CREDENTIAL: usize = 160;
const MAX_BODY: usize = 16 * 1024;
const MAX_HEADERS: usize = 16 * 1024;
const MAX_CONNECTIONS: usize = 16;
const MAX_REQUESTS: usize = 8;
const REQUEST_TIME: Duration = Duration::from_secs(2);
const CONNECTION_TIME: Duration = Duration::from_secs(5);
const FORM: &[u8] = b"state=synthetic-wire-state&code=synthetic-wire-code";
const START_LOCATION: &str = "https://slack.com/openid/connect/authorize?client_id=synthetic-never-send&state=synthetic-wire-state";
const SET_A: &str = "__Host-slacklogger-probe-a=synthetic-a; Path=/; Secure; HttpOnly; SameSite=None; Max-Age=60; Expires=Thu, 01 Jan 2037 00:00:00 GMT";
const SET_B: &str = "__Host-slacklogger-probe-b=synthetic-b; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age=60; Expires=Thu, 01 Jan 2037 00:00:00 GMT";
const CLEAR_A: &str = "__Host-slacklogger-probe-a=; Path=/; Secure; HttpOnly; SameSite=None; Max-Age=0; Expires=Thu, 01 Jan 1970 00:00:00 GMT";
const CLEAR_B: &str = "__Host-slacklogger-probe-b=; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age=0; Expires=Thu, 01 Jan 1970 00:00:00 GMT";

struct Probe {
    proof_hash: [u8; 32],
    deadline: Instant,
    requests: Semaphore,
}

fn token_shape(value: &str) -> bool {
    value.len() == 69
        && value.starts_with("slhp_")
        && value.as_bytes()[5..]
            .iter()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
}

// The launcher supplies an absolute expiry, not a duration renewed on every restart.
fn credential(bytes: &[u8], now: u64) -> Result<([u8; 32], u64), ()> {
    if bytes.len() > MAX_CREDENTIAL || !bytes.ends_with(b"\n") {
        return Err(());
    }
    let text = std::str::from_utf8(bytes).map_err(|_| ())?;
    let parts: Vec<_> = text.strip_suffix('\n').ok_or(())?.split('\n').collect();
    if parts.len() != 3 || parts[0] != "slacklogger-https-probe-v1" {
        return Err(());
    }
    if parts[1].is_empty() || !parts[1].bytes().all(|b| b.is_ascii_digit()) {
        return Err(());
    }
    let expires: u64 = parts[1].parse().map_err(|_| ())?;
    let remaining = expires.checked_sub(now).ok_or(())?;
    if remaining == 0 || remaining > MAX_LIFETIME || !token_shape(parts[2]) {
        return Err(());
    }
    Ok((Sha256::digest(parts[2].as_bytes()).into(), remaining))
}

fn load_credential(path: &Path, now: u64) -> Result<([u8; 32], u64), ()> {
    if !path.is_absolute()
        || path
            .components()
            .any(|p| !matches!(p, Component::RootDir | Component::Normal(_)))
    {
        return Err(());
    }
    // Refuse symlink components, including a symlinked parent directory.
    for ancestor in path.ancestors() {
        if fs::symlink_metadata(ancestor)
            .map_err(|_| ())?
            .file_type()
            .is_symlink()
        {
            return Err(());
        }
    }
    // SAFETY: geteuid has no arguments or memory-safety preconditions.
    let uid = unsafe { libc::geteuid() };
    let parent = fs::metadata(path.parent().ok_or(())?).map_err(|_| ())?;
    if !parent.is_dir() || parent.uid() != uid || parent.mode() & 0o7777 != 0o700 {
        return Err(());
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .map_err(|_| ())?;
    let metadata = file.metadata().map_err(|_| ())?;
    if !metadata.is_file()
        || metadata.uid() != uid
        || metadata.mode() & 0o7777 != 0o600
        || metadata.nlink() != 1
        || metadata.len() > MAX_CREDENTIAL as u64
    {
        return Err(());
    }
    let mut bytes = Vec::new();
    let read = file.take(MAX_CREDENTIAL as u64 + 1).read_to_end(&mut bytes);
    let result = if read.is_ok() {
        credential(&bytes, now)
    } else {
        Err(())
    };
    bytes.fill(0);
    result
}

fn proof(headers: &HeaderMap, expected: &[u8; 32]) -> bool {
    let mut found = None;
    for value in headers.get_all(header::COOKIE) {
        let Ok(value) = value.to_str() else {
            return false;
        };
        for pair in value.split(';') {
            let Some((name, value)) = pair.trim().split_once('=') else {
                return false;
            };
            if name == PROOF_COOKIE {
                if found.is_some() || !token_shape(value) {
                    return false;
                }
                found = Some(value);
            }
        }
    }
    let Some(value) = found else { return false };
    let actual: [u8; 32] = Sha256::digest(value.as_bytes()).into();
    let mut difference = 0_u8;
    for (left, right) in actual.iter().zip(expected) {
        difference |= std::hint::black_box(left ^ right);
    }
    difference == 0
}

fn single<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let mut values = headers.get_all(name).iter();
    let value = values.next()?.to_str().ok()?;
    if values.next().is_some() {
        None
    } else {
        Some(value)
    }
}

fn reply(status: StatusCode, body: &'static str) -> Response {
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert("x-slacklogger-synthetic", HeaderValue::from_static(MARKER));
    headers.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    headers.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        "x-robots-tag",
        HeaderValue::from_static("noindex, nofollow"),
    );
    headers.insert(
        "content-security-policy",
        HeaderValue::from_static(
            "default-src 'none'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
        ),
    );
    response
}

fn rejected(status: StatusCode) -> Response {
    reply(status, "{\"error\":\"synthetic_probe_rejected\"}")
}

fn redirect(location: &'static str, clear: bool) -> Response {
    let mut response = reply(StatusCode::SEE_OTHER, "");
    response
        .headers_mut()
        .insert(header::LOCATION, HeaderValue::from_static(location));
    for cookie in if clear {
        [CLEAR_A, CLEAR_B]
    } else {
        [SET_A, SET_B]
    } {
        response
            .headers_mut()
            .append(header::SET_COOKIE, HeaderValue::from_static(cookie));
    }
    response
}

async fn handle(State(probe): State<Arc<Probe>>, request: Request) -> Response {
    if Instant::now() >= probe.deadline {
        return rejected(StatusCode::SERVICE_UNAVAILABLE);
    }
    let Ok(_permit) = probe.requests.try_acquire() else {
        return rejected(StatusCode::SERVICE_UNAVAILABLE);
    };
    if request.uri().to_string().len() > 8192
        || request
            .headers()
            .iter()
            .map(|(k, v)| k.as_str().len() + v.len())
            .sum::<usize>()
            > MAX_HEADERS
    {
        return rejected(StatusCode::PAYLOAD_TOO_LARGE);
    }
    if !proof(request.headers(), &probe.proof_hash) {
        return rejected(StatusCode::UNAUTHORIZED);
    }
    if request.uri().query().is_some() {
        return rejected(StatusCode::BAD_REQUEST);
    }
    let path = request.uri().path();
    let expected_method = match path {
        "/auth/slack/config" | "/auth/slack/finish" | "/api/v1/me" => Method::GET,
        "/auth/slack/start"
        | "/auth/slack/callback"
        | "/auth/slack/complete"
        | "/auth/slack/logout" => Method::POST,
        _ => return rejected(StatusCode::NOT_FOUND),
    };
    if request.method() != expected_method {
        return rejected(StatusCode::METHOD_NOT_ALLOWED);
    }
    let callback = path == "/auth/slack/callback";
    if expected_method == Method::POST {
        let expected_origin = if callback {
            "https://slack.com"
        } else {
            ORIGIN
        };
        if single(request.headers(), "origin") != Some(expected_origin) {
            return rejected(StatusCode::FORBIDDEN);
        }
        if !callback
            && request.headers().contains_key("sec-fetch-site")
            && single(request.headers(), "sec-fetch-site") != Some("same-origin")
        {
            return rejected(StatusCode::FORBIDDEN);
        }
    }
    if callback
        && single(request.headers(), "content-type")
            .and_then(|v| v.split(';').next())
            .map(str::trim)
            != Some("application/x-www-form-urlencoded")
    {
        return rejected(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }
    let path = path.to_owned();
    let body = match timeout(REQUEST_TIME, to_bytes(request.into_body(), MAX_BODY)).await {
        Ok(Ok(body)) => body,
        Ok(Err(_)) => return rejected(StatusCode::PAYLOAD_TOO_LARGE),
        Err(_) => return rejected(StatusCode::REQUEST_TIMEOUT),
    };
    if Instant::now() >= probe.deadline {
        return rejected(StatusCode::SERVICE_UNAVAILABLE);
    }
    if !callback && !body.is_empty() {
        return rejected(StatusCode::BAD_REQUEST);
    }
    match path.as_str() {
        "/auth/slack/config" => reply(
            StatusCode::OK,
            "{\"synthetic\":true,\"probe\":\"cloudflare-https-wire-v1\"}",
        ),
        "/auth/slack/start" => redirect(START_LOCATION, false),
        "/auth/slack/callback" if body.as_ref() == FORM => redirect("/auth/slack/finish", true),
        "/auth/slack/callback" | "/api/v1/me" => rejected(StatusCode::UNAUTHORIZED),
        "/auth/slack/finish" => {
            let mut response = reply(
                StatusCode::OK,
                "<!doctype html><title>Synthetic transport probe</title><p>Synthetic transport only. No login or database session.</p>",
            );
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/html; charset=utf-8"),
            );
            response
        }
        "/auth/slack/complete" => reply(
            StatusCode::OK,
            "{\"synthetic\":true,\"authenticated\":false}",
        ),
        "/auth/slack/logout" => redirect("/", true),
        _ => rejected(StatusCode::NOT_FOUND),
    }
}

fn router(probe: Arc<Probe>) -> Router {
    Router::new().fallback(handle).with_state(probe)
}

// Limit idle/partial-header connections too, not only requests reaching the handler.
struct BoundedListener {
    listener: TcpListener,
    connections: Arc<Semaphore>,
}

struct BoundedIo<T = TcpStream> {
    stream: T,
    deadline: Pin<Box<Sleep>>,
    _permit: OwnedSemaphorePermit,
}

impl<T> BoundedIo<T> {
    fn expired(&mut self, cx: &mut Context<'_>) -> bool {
        self.deadline.as_mut().poll(cx).is_ready()
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for BoundedIo<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.expired(cx) {
            return Poll::Ready(Err(io::ErrorKind::TimedOut.into()));
        }
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for BoundedIo<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.expired(cx) {
            return Poll::Ready(Err(io::ErrorKind::TimedOut.into()));
        }
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.expired(cx) {
            return Poll::Ready(Err(io::ErrorKind::TimedOut.into()));
        }
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

impl Listener for BoundedListener {
    type Io = BoundedIo;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            match self.listener.accept().await {
                Ok((stream, address)) => {
                    if let Ok(permit) = self.connections.clone().try_acquire_owned() {
                        return (
                            BoundedIo {
                                stream,
                                deadline: Box::pin(tokio::time::sleep(CONNECTION_TIME)),
                                _permit: permit,
                            },
                            address,
                        );
                    }
                    drop(stream);
                    tokio::task::yield_now().await;
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.listener.local_addr()
    }
}

async fn run() -> Result<(), ()> {
    let started = Instant::now();
    let wall_now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| ())?;
    if std::env::var("SLACKLOGGER_HTTPS_SYNTHETIC").as_deref() != Ok("1")
        || std::env::args_os().len() != 1
    {
        return Err(());
    }
    let path = std::env::var_os("SLACKLOGGER_HTTPS_PROBE_FILE").ok_or(())?;
    let (proof_hash, remaining) = load_credential(Path::new(&path), wall_now.as_secs())?;
    // Do not gain a fractional second by restarting against the same Unix expiry.
    let lifetime = Duration::from_secs(remaining)
        .checked_sub(Duration::from_nanos(u64::from(wall_now.subsec_nanos())))
        .ok_or(())?;
    let deadline = started + lifetime;
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .map_err(|_| ())?;
    let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
        .map_err(|_| ())?;
    let listener = TcpListener::bind("127.0.0.1:8086").await.map_err(|_| ())?;
    let app = router(Arc::new(Probe {
        proof_hash,
        deadline,
        requests: Semaphore::new(MAX_REQUESTS),
    }));
    let listener = BoundedListener {
        listener,
        connections: Arc::new(Semaphore::new(MAX_CONNECTIONS)),
    };
    // Start graceful draining before expiry; the outer deadline is a hard stop.
    let drain_at = deadline
        .checked_sub(Duration::from_secs(3))
        .unwrap_or(started)
        .max(started);
    let server = axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            tokio::select! {
                _ = terminate.recv() => {},
                _ = interrupt.recv() => {},
                _ = sleep_until(drain_at) => {},
            }
        })
        .into_future();
    tokio::pin!(server);
    tokio::select! {
        result = &mut server => result.map_err(|_| ()),
        _ = sleep_until(deadline) => Ok(()),
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    // No request tracing or raw errors; even unexpected panic output is fixed.
    std::panic::set_hook(Box::new(|_| eprintln!("synthetic_probe_failed")));
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(()) => {
            eprintln!("synthetic_probe_failed");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower::ServiceExt;

    // Public unit-test fixture, never a launcher credential.
    const KEY: &str = "slhp_0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn fixture() -> Arc<Probe> {
        Arc::new(Probe {
            proof_hash: Sha256::digest(KEY.as_bytes()).into(),
            deadline: Instant::now() + Duration::from_secs(30),
            requests: Semaphore::new(MAX_REQUESTS),
        })
    }

    fn request(method: Method, path: &str, body: &'static [u8]) -> Request {
        Request::builder()
            .method(method)
            .uri(path)
            .header(header::COOKIE, format!("{PROOF_COOKIE}={KEY}"))
            .header(header::ORIGIN, ORIGIN)
            .body(Body::from(body))
            .unwrap()
    }

    async fn send(request: Request) -> Response {
        router(fixture()).oneshot(request).await.unwrap()
    }

    async fn text(response: Response) -> String {
        let bytes = to_bytes(response.into_body(), MAX_BODY).await.unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    #[test]
    fn credential_deadline_is_absolute_and_bounded() {
        let input = format!("slacklogger-https-probe-v1\n1180\n{KEY}\n");
        assert_eq!(credential(input.as_bytes(), 1000).unwrap().1, 180);
        assert_eq!(credential(input.as_bytes(), 1100).unwrap().1, 80);
        assert!(credential(input.as_bytes(), 999).is_err());
        assert!(credential(input.as_bytes(), 1180).is_err());
        assert!(credential(input.as_bytes(), 1181).is_err());
    }

    #[test]
    fn credential_rejects_other_tokens_and_extra_input() {
        for input in [
            "slacklogger-https-probe-v1\n1100\nxoxb-SYNTHETIC-DUMMY-TOKEN\n".to_owned(),
            format!("wrong-kind\n1100\n{KEY}\n"),
            format!("slacklogger-https-probe-v1\n1100\n{KEY}\nextra\n"),
            format!("slacklogger-https-probe-v1\n1100\n{KEY}"),
            format!("slacklogger-https-probe-v1\n+1100\n{KEY}\n"),
        ] {
            assert!(credential(input.as_bytes(), 1000).is_err());
        }
    }

    #[tokio::test]
    async fn missing_wrong_and_duplicate_proof_cannot_start() {
        let state = fixture();
        for cookie in [
            None,
            Some("__Host-slacklogger-probe=wrong".to_owned()),
            Some(format!("{PROOF_COOKIE}={KEY}; {PROOF_COOKIE}={KEY}")),
        ] {
            let mut req = request(Method::POST, "/auth/slack/start", b"");
            req.headers_mut().remove(header::COOKIE);
            if let Some(cookie) = cookie {
                req.headers_mut()
                    .insert(header::COOKIE, cookie.parse().unwrap());
            }
            let response = router(state.clone()).oneshot(req).await.unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
            assert!(!response.headers().contains_key(header::SET_COOKIE));
            assert!(!response.headers().contains_key(header::LOCATION));
            assert_eq!(
                text(response).await,
                "{\"error\":\"synthetic_probe_rejected\"}"
            );
        }
        let mut req = request(Method::POST, "/auth/slack/start", b"");
        req.headers_mut().append(
            header::COOKIE,
            format!("{PROOF_COOKIE}={KEY}").parse().unwrap(),
        );
        assert_eq!(
            router(state).oneshot(req).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn start_keeps_two_cookie_fields_and_no_proof_disclosure() {
        let response = send(request(Method::POST, "/auth/slack/start", b"")).await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()[header::LOCATION], START_LOCATION);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        let cookies: Vec<_> = response
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .map(|v| v.to_str().unwrap())
            .collect();
        assert_eq!(cookies, [SET_A, SET_B]);
        assert!(
            cookies
                .iter()
                .all(|v| v.contains("Expires=Thu,") && !v.contains(KEY))
        );
        assert!(text(response).await.is_empty());
    }

    #[tokio::test]
    async fn post_origin_and_fetch_site_fail_closed() {
        for origin in [
            None,
            Some("null"),
            Some("https://other.invalid"),
            Some("https://slack.com"),
        ] {
            let mut req = request(Method::POST, "/auth/slack/start", b"");
            req.headers_mut().remove(header::ORIGIN);
            if let Some(origin) = origin {
                req.headers_mut()
                    .insert(header::ORIGIN, origin.parse().unwrap());
            }
            assert_eq!(send(req).await.status(), StatusCode::FORBIDDEN);
        }
        let mut req = request(Method::POST, "/auth/slack/start", b"");
        req.headers_mut()
            .append(header::ORIGIN, HeaderValue::from_static(ORIGIN));
        assert_eq!(send(req).await.status(), StatusCode::FORBIDDEN);
        let mut req = request(Method::POST, "/auth/slack/start", b"");
        req.headers_mut()
            .insert("sec-fetch-site", HeaderValue::from_static("cross-site"));
        assert_eq!(send(req).await.status(), StatusCode::FORBIDDEN);
    }

    fn callback(body: &'static [u8]) -> Request {
        let mut req = request(Method::POST, "/auth/slack/callback", body);
        req.headers_mut().insert(
            header::ORIGIN,
            HeaderValue::from_static("https://slack.com"),
        );
        req.headers_mut()
            .insert("sec-fetch-site", HeaderValue::from_static("cross-site"));
        req.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/x-www-form-urlencoded; charset=UTF-8"),
        );
        req
    }

    #[tokio::test]
    async fn callback_form_post_redirects_without_echo() {
        let response = send(callback(FORM)).await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()[header::LOCATION], "/auth/slack/finish");
        let cookies: Vec<_> = response
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .map(|v| v.to_str().unwrap())
            .collect();
        assert_eq!(cookies, [CLEAR_A, CLEAR_B]);
        assert!(text(response).await.is_empty());
        let response = send(callback(b"code=arbitrary-do-not-echo&state=wrong")).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            text(response).await,
            "{\"error\":\"synthetic_probe_rejected\"}"
        );
    }

    #[tokio::test]
    async fn callback_requires_form_content_type_and_synthetic_origin() {
        let mut req = callback(FORM);
        req.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        assert_eq!(send(req).await.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
        let mut req = callback(FORM);
        req.headers_mut().remove(header::ORIGIN);
        assert_eq!(send(req).await.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn only_existing_routes_methods_and_empty_noncallback_bodies() {
        for (method, path, body, status) in [
            (
                Method::GET,
                "/unknown",
                b"".as_slice(),
                StatusCode::NOT_FOUND,
            ),
            (
                Method::GET,
                "/auth/slack/start",
                b"".as_slice(),
                StatusCode::METHOD_NOT_ALLOWED,
            ),
            (
                Method::GET,
                "/api/v1/me?secret=never-echo",
                b"".as_slice(),
                StatusCode::BAD_REQUEST,
            ),
            (
                Method::POST,
                "/auth/slack/complete",
                b"never-echo".as_slice(),
                StatusCode::BAD_REQUEST,
            ),
        ] {
            let response = send(request(method, path, body)).await;
            assert_eq!(response.status(), status);
            assert_eq!(
                text(response).await,
                "{\"error\":\"synthetic_probe_rejected\"}"
            );
        }
    }

    #[tokio::test]
    async fn config_finish_complete_logout_are_explicitly_synthetic() {
        for path in ["/auth/slack/config", "/auth/slack/finish"] {
            let response = send(request(Method::GET, path, b"")).await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()["x-slacklogger-synthetic"], MARKER);
            assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
            assert!(!text(response).await.contains(KEY));
        }
        let response = send(request(Method::POST, "/auth/slack/complete", b"")).await;
        assert_eq!(
            text(response).await,
            "{\"synthetic\":true,\"authenticated\":false}"
        );
        let response = send(request(Method::POST, "/auth/slack/logout", b"")).await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()[header::LOCATION], "/");
        assert_eq!(
            response
                .headers()
                .get_all(header::SET_COOKIE)
                .iter()
                .count(),
            2
        );
    }

    #[tokio::test]
    async fn api_never_claims_authenticated_identity() {
        let response = send(request(Method::GET, "/api/v1/me", b"")).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            text(response).await,
            "{\"error\":\"synthetic_probe_rejected\"}"
        );
    }

    #[tokio::test]
    async fn body_and_header_limits_are_enforced() {
        let mut req = callback(FORM);
        *req.body_mut() = Body::from(vec![b'x'; MAX_BODY + 1]);
        assert_eq!(send(req).await.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let mut req = request(Method::GET, "/auth/slack/config", b"");
        req.headers_mut().insert(
            "x-large",
            HeaderValue::from_str(&"x".repeat(MAX_HEADERS)).unwrap(),
        );
        assert_eq!(send(req).await.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn request_capacity_and_expiry_fail_closed() {
        let state = fixture();
        let _permits = state
            .requests
            .acquire_many(MAX_REQUESTS as u32)
            .await
            .unwrap();
        let response = router(state.clone())
            .oneshot(request(Method::GET, "/auth/slack/config", b""))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let expired = Arc::new(Probe {
            proof_hash: state.proof_hash,
            deadline: Instant::now(),
            requests: Semaphore::new(MAX_REQUESTS),
        });
        let response = router(expired)
            .oneshot(request(Method::GET, "/auth/slack/config", b""))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn idle_connection_expires_and_releases_capacity() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let connections = Arc::new(Semaphore::new(1));
        let (stream, _peer) = tokio::io::duplex(64);
        let mut bounded = BoundedIo {
            stream,
            deadline: Box::pin(sleep_until(Instant::now())),
            _permit: connections.clone().acquire_owned().await.unwrap(),
        };
        assert!(connections.clone().try_acquire_owned().is_err());
        let error = bounded.read(&mut [0; 1]).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert_eq!(
            bounded.write(b"x").await.unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        drop(bounded);
        assert!(connections.try_acquire_owned().is_ok());
    }
}
