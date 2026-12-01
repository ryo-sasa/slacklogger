//! Bounded fixture-A HTTP mock for a separately approved D0 service smoke.
//! No DB, files, proxy, attachment URLs, or upstream requests.
use archive_core::SlackTs;
use axum::{
    Router,
    extract::{Request, State},
    http::{Method, StatusCode},
    response::{IntoResponse, Response},
};
use clap::Parser;
use serde_json::{Value, json};
use std::{
    future::IntoFuture,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

const TOKEN: &str = "d0-synthetic-not-a-slack-secret";
const QUERY_LIMIT: usize = 4096;
const RESPONSE_LIMIT: usize = 16384;

#[derive(Parser)]
struct Options {
    #[arg(long, default_value_t = 0)]
    port: u16,
    #[arg(long, default_value_t = 10000)]
    max_requests: u64,
    #[arg(long, default_value_t = 3600)]
    lifetime_seconds: u64,
}
impl Options {
    fn validate(&self) -> Result<(), &'static str> {
        if !(1..=100000).contains(&self.max_requests)
            || !(1..=86400).contains(&self.lifetime_seconds)
        {
            return Err("invalid_bounds");
        }
        Ok(())
    }
}
fn guard(mode: Option<&str>, token_present: bool, file_present: bool) -> Result<(), &'static str> {
    if mode != Some("d0") {
        return Err("d0_required");
    }
    if token_present || file_present {
        return Err("secret_configuration_rejected");
    }
    Ok(())
}
struct Fixture {
    records: Vec<Value>,
    requests: AtomicU64,
    max_requests: u64,
    stop: tokio::sync::Notify,
}
impl Fixture {
    fn new(seconds: i64, max_requests: u64) -> Self {
        let root = format!("{}.000001", seconds - 30);
        let reply = format!("{}.000001", seconds - 20);
        let other = format!("{}.000001", seconds - 10);
        let message = |ts: &str, thread: &str, text: &str| {
            json!({
                "type":"message", "team":"T_SYN_A", "channel":"C_SYN_A", "user":"U_SYN_A",
                "ts":ts,"thread_ts":thread,"text":text
            })
        };
        Self {
            records: vec![
                message(&root, &root, "D0 synthetic parent"),
                message(&reply, &root, "D0 synthetic reply"),
                message(&other, &other, "D0 synthetic separate message"),
            ],
            requests: AtomicU64::new(0),
            max_requests,
            stop: tokio::sync::Notify::new(),
        }
    }
}
fn rejected(code: &'static str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        axum::Json(json!({"ok":false,"error":code})),
    )
        .into_response()
}
fn response(value: Value) -> Response {
    match serde_json::to_vec(&value) {
        Ok(bytes) if bytes.len() <= RESPONSE_LIMIT => {
            ([("content-type", "application/json")], bytes).into_response()
        }
        _ => rejected("response_bound"),
    }
}
fn query_pairs(raw: &str) -> Result<Vec<(&str, &str)>, &'static str> {
    if raw.len() > QUERY_LIMIT {
        return Err("query_bound");
    }
    if raw.is_empty() {
        return Ok(vec![]);
    }
    let mut pairs = Vec::new();
    for part in raw.split('&') {
        let (key, value) = part.split_once('=').ok_or("invalid_query")?;
        if key.is_empty() || value.is_empty() || pairs.iter().any(|(prior, _)| *prior == key) {
            return Err("invalid_query");
        }
        pairs.push((key, value));
        if pairs.len() > 7 {
            return Err("query_bound");
        }
    }
    Ok(pairs)
}
async fn handle(State(fixture): State<Arc<Fixture>>, request: Request) -> Response {
    let count = fixture.requests.fetch_add(1, Ordering::SeqCst);
    if count >= fixture.max_requests {
        fixture.stop.notify_one();
        return rejected("request_bound");
    }
    if count + 1 == fixture.max_requests {
        fixture.stop.notify_one();
    }
    if request.uri().to_string().len() > QUERY_LIMIT + 128 {
        return rejected("request_bound");
    }
    if request
        .headers()
        .iter()
        .map(|(k, v)| k.as_str().len() + v.len())
        .sum::<usize>()
        > 8192
    {
        return rejected("header_bound");
    }
    let expected_auth = format!("Bearer {TOKEN}");
    if request
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        != Some(expected_auth.as_str())
    {
        return rejected("invalid_auth");
    }
    let path = request.uri().path().to_owned();
    let method = request.method().clone();
    let raw = request.uri().query().unwrap_or("").to_owned();
    let pairs = match query_pairs(&raw) {
        Ok(pairs) => pairs,
        Err(code) => return rejected(code),
    };
    // All methods have an empty body; reject even one byte and bound reading.
    match tokio::time::timeout(
        Duration::from_secs(2),
        axum::body::to_bytes(request.into_body(), 1),
    )
    .await
    {
        Ok(Ok(bytes)) if bytes.is_empty() => {}
        _ => return rejected("body_rejected"),
    }
    let get = |key: &str| pairs.iter().find(|(k, _)| *k == key).map(|(_, v)| *v);
    if path == "/api/auth.test" {
        if method != Method::POST || !pairs.is_empty() {
            return rejected("invalid_request");
        }
        // This identity field is parsed as metadata only; it is never fetched.
        return response(
            json!({"ok":true,"team_id":"T_SYN_A","url":"https://d0-synthetic.slack.com/"}),
        );
    }
    if method != Method::GET || get("channel") != Some("C_SYN_A") {
        return rejected("invalid_request");
    }
    if path == "/api/conversations.info" {
        if pairs.len() != 1 {
            return rejected("invalid_query");
        }
        return response(
            json!({"ok":true,"context_team_id":"T_SYN_A","channel":{"id":"C_SYN_A","is_private":false,"is_im":false,"is_mpim":false,"is_channel":true,"is_member":true,"is_archived":false,"is_shared":false,"is_ext_shared":false,"is_org_shared":false,"is_group":false}}),
        );
    }
    if !matches!(
        path.as_str(),
        "/api/conversations.history" | "/api/conversations.replies"
    ) {
        return rejected("unknown_route");
    }
    let replies = path.ends_with("replies");
    if pairs.iter().any(|(k, _)| {
        ![
            "channel",
            "limit",
            "inclusive",
            "oldest",
            "latest",
            "cursor",
        ]
        .contains(k)
            && !(replies && *k == "ts")
    }) || get("limit") != Some("100")
        || get("inclusive") != Some("false")
        || get("cursor").is_some()
    {
        return rejected("invalid_query");
    }
    let bounds = get("oldest")
        .and_then(|s| SlackTs::parse(s).ok())
        .zip(get("latest").and_then(|s| SlackTs::parse(s).ok()));
    let Some((oldest, latest)) = bounds else {
        return rejected("invalid_window");
    };
    if oldest >= latest {
        return rejected("invalid_window");
    }
    let thread = if replies {
        let Some(ts) = get("ts").and_then(|s| SlackTs::parse(s).ok()) else {
            return rejected("invalid_thread");
        };
        if !fixture.records.iter().any(|record| {
            record["ts"].as_str() == Some(ts.as_str()) && record["thread_ts"] == record["ts"]
        }) {
            return rejected("invalid_thread");
        }
        Some(ts)
    } else {
        None
    };
    let messages: Vec<_> = fixture
        .records
        .iter()
        .filter(|record| {
            let ts = SlackTs::parse(record["ts"].as_str().unwrap()).unwrap();
            ts > oldest
                && ts < latest
                && match &thread {
                    Some(root) => record["thread_ts"].as_str() == Some(root.as_str()),
                    None => record["ts"] == record["thread_ts"],
                }
        })
        .cloned()
        .collect();
    response(
        json!({"ok":true,"messages":messages,"has_more":false,"response_metadata":{"next_cursor":""}}),
    )
}
fn router(fixture: Arc<Fixture>) -> Router {
    Router::new().fallback(handle).with_state(fixture)
}
#[tokio::main]
async fn main() {
    if let Err(code) = run().await {
        eprintln!("d0-slack-http: error={code}");
        std::process::exit(1);
    }
}
async fn run() -> Result<(), &'static str> {
    let options = Options::try_parse().map_err(|_| "invalid_options")?;
    options.validate()?;
    guard(
        std::env::var("SLACKLOGGER_MODE").ok().as_deref(),
        std::env::var_os("SLACKLOGGER_SLACK_TOKEN").is_some(),
        std::env::var_os("SLACKLOGGER_SLACK_TOKEN_FILE").is_some(),
    )?;
    let fixture = Arc::new(Fixture::new(
        chrono::Utc::now().timestamp(),
        options.max_requests,
    ));
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, options.port))
        .await
        .map_err(|_| "bind_failed")?;
    let port = listener.local_addr().map_err(|_| "address_failed")?.port();
    println!(
        "d0-slack-http: fixture=synthetic-A port={port} max_requests={} lifetime_seconds={}",
        options.max_requests, options.lifetime_seconds
    );
    // Stop accepting immediately on a bound/signal. Returning from main also
    // drops this example's runtime/connection tasks; no unrelated process is
    // signalled, and idle clients cannot extend a graceful drain indefinitely.
    tokio::select! {
        result = axum::serve(listener, router(fixture.clone())).into_future() => {
            result.map_err(|_| "server_failed")?;
        }
        result = tokio::signal::ctrl_c() => { result.map_err(|_| "signal_failed")?; }
        _ = tokio::time::sleep(Duration::from_secs(options.lifetime_seconds)) => {}
        _ = fixture.stop.notified() => {}
    }
    println!(
        "d0-slack-http: stopped requests={}",
        fixture.requests.load(Ordering::SeqCst)
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request as HttpRequest;
    use tower::ServiceExt;
    async fn call(path: &str, method: Method, auth: &str) -> (StatusCode, Value) {
        let fixture = Arc::new(Fixture::new(1700000100, 100));
        let request = HttpRequest::builder()
            .method(method)
            .uri(path)
            .header("authorization", auth)
            .body(Body::empty())
            .unwrap();
        let result = router(fixture).oneshot(request).await.unwrap();
        let status = result.status();
        let bytes = axum::body::to_bytes(result.into_body(), RESPONSE_LIMIT)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }
    #[test]
    fn guards_and_option_bounds() {
        assert!(guard(Some("d0"), false, false).is_ok());
        for (mode, t, f) in [
            (None, false, false),
            (Some("prod"), false, false),
            (Some("d0"), true, false),
            (Some("d0"), false, true),
        ] {
            assert!(guard(mode, t, f).is_err());
        }
        for (requests, seconds) in [(0, 1), (100001, 1), (1, 0), (1, 86401)] {
            assert!(
                Options {
                    port: 0,
                    max_requests: requests,
                    lifetime_seconds: seconds
                }
                .validate()
                .is_err()
            );
        }
        assert!(Options::try_parse_from(["mock", "--bind", "0.0.0.0"]).is_err());
        assert!(Options::try_parse_from(["mock", "--port", "hostname"]).is_err());
    }
    #[test]
    fn stable_fixture_and_query_bounds() {
        let a = Fixture::new(1700000100, 100);
        let b = Fixture::new(1700000100, 100);
        assert!(a.records == b.records);
        assert_eq!(a.records.len(), 3);
        assert_eq!(a.records[0]["ts"], "1700000070.000001");
        assert!(query_pairs("channel=a&channel=b").is_err());
        assert!(query_pairs(&"a".repeat(4097)).is_err());
    }
    #[tokio::test]
    async fn request_caps_body_and_strict_queries() {
        let auth = format!("Bearer {TOKEN}");
        let fixture = Arc::new(Fixture::new(1700000100, 1));
        for expected in [StatusCode::OK, StatusCode::BAD_REQUEST] {
            let request = HttpRequest::builder()
                .method(Method::POST)
                .uri("/api/auth.test")
                .header("authorization", &auth)
                .body(Body::empty())
                .unwrap();
            assert_eq!(
                router(fixture.clone())
                    .oneshot(request)
                    .await
                    .unwrap()
                    .status(),
                expected
            );
        }
        let request = HttpRequest::builder()
            .method(Method::POST)
            .uri("/api/auth.test")
            .header("authorization", &auth)
            .body(Body::from("body-sentinel"))
            .unwrap();
        let result = router(Arc::new(Fixture::new(1700000100, 100)))
            .oneshot(request)
            .await
            .unwrap();
        assert_eq!(result.status(), StatusCode::BAD_REQUEST);
        let info = call(
            "/api/conversations.info?channel=C_SYN_A",
            Method::GET,
            &auth,
        )
        .await;
        assert_eq!(info.1["channel"]["id"], "C_SYN_A");
        let base = "channel=C_SYN_A&limit=100&inclusive=false&oldest=1700000000.000001&latest=1700000200.000001";
        for query in [
            base.replace("limit=100", "limit=99"),
            base.replace("inclusive=false", "inclusive=true"),
            format!("{base}&cursor=cursor-sentinel"),
            format!("{base}&unknown=query-sentinel"),
            base.replace("1700000000.000001", "01700000000.000001"),
        ] {
            let (status, value) = call(
                &format!("/api/conversations.history?{query}"),
                Method::GET,
                &auth,
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            let safe = value.to_string();
            assert!(!safe.contains("sentinel"));
            assert!(!safe.contains("Bearer"));
        }
    }
    #[tokio::test]
    async fn route_identity_history_replies_and_fail_closed() {
        let auth = format!("Bearer {TOKEN}");
        let (_, identity) = call("/api/auth.test", Method::POST, &auth).await;
        assert_eq!(identity["team_id"], "T_SYN_A");
        let query = "channel=C_SYN_A&limit=100&inclusive=false&oldest=1700000000.000001&latest=1700000200.000001";
        let (status, history) = call(
            &format!("/api/conversations.history?{query}"),
            Method::GET,
            &auth,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(history["messages"].as_array().unwrap().len(), 2);
        let (_, replies) = call(
            &format!("/api/conversations.replies?{query}&ts=1700000070.000001"),
            Method::GET,
            &auth,
        )
        .await;
        assert_eq!(replies["messages"].as_array().unwrap().len(), 2);
        for path in [
            "/unknown",
            "/api/conversations.history?channel=C_OTHER",
            "/api/conversations.history?channel=C_SYN_A&limit=100&inclusive=false&oldest=bad&latest=bad",
        ] {
            let (status, value) = call(path, Method::GET, &auth).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert!(value.get("messages").is_none());
        }
        let (status, value) =
            call("/api/auth.test", Method::POST, "Bearer sensitive-sentinel").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(!value.to_string().contains("sensitive-sentinel"));
    }
}
