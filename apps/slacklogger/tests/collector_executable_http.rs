//! Deployable executable proof, not a test-binary/in-process source proof.
//!
//! Non-ignored checks spawn CARGO_BIN_EXE_slacklogger without DB credentials.
//! The ignored check requires a fresh PG17/pg_tde test DB in a private Linux
//! network namespace. It migrates/seeds that DB only; it never resets existing
//! fixture rows. Its HTTP server and child processes are ephemeral Rust tasks.

#[path = "support/d0_isolation.rs"]
mod d0_isolation;

use std::{
    collections::{BTreeMap, VecDeque},
    process::{ExitStatus, Stdio},
    str::FromStr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use archive_adapters::{LATE_THREAD_LOOKBACK_SECONDS, PgStore};
use archive_core::{SlackTs, synthetic_fixture};
use archive_sources::{
    CollectorState, CollectorStateStore, CollectorTarget, MAX_HISTORY_PAGE_LIMIT, PendingWindow,
};
use axum::{
    Json, Router,
    extract::{OriginalUri, Query, State},
    http::{HeaderMap, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde_json::{Value, json};
use sqlx::{
    ConnectOptions, PgPool, Row,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, Command},
    sync::Notify,
    task::JoinHandle,
};

const WORKSPACE: &str = "11111111-1111-4111-8111-111111111111";
const CHANNEL: &str = "22222222-2222-4222-8222-222222222222";
const SYNTHETIC_TOKEN: &str = "d0-synthetic-not-a-slack-secret";
const BODY_MARKER: &str = "D0_COLLECTOR_HTTP_BODY_NOT_FOR_LOGS";
const RAW_ERROR_MARKER: &str = "D0_UPSTREAM_RAW_ERROR_NOT_FOR_LOGS";
const CURSOR: &str = "d0-synthetic-next-page";
const ISOLATED_OPT_IN: &str = "SLACKLOGGER_D0_ISOLATED_COLLECTOR_HTTP_TEST";
const CHILD_TIMEOUT: Duration = Duration::from_secs(30);

// Never Debug-format external errors, connection options, output or payloads.
fn safe<T, E>(result: Result<T, E>, label: &'static str) -> T {
    match result {
        Ok(value) => value,
        Err(_) => panic!("{label}"),
    }
}

fn cli_base() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_slacklogger"));
    command
        .env_clear()
        .env("SLACKLOGGER_MODE", "d0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    command
}

fn collector_command(base_url: &str) -> Command {
    let mut command = cli_base();
    command.args([
        "slack-collect",
        "--team-id",
        "T_SYN_A",
        "--archive-workspace-id",
        WORKSPACE,
        "--archive-channel-id",
        CHANNEL,
        "--d0-synthetic-slack-base-url",
        base_url,
        "--overlap-seconds",
        "600",
    ]);
    command
}

struct CapturedOutput {
    status: ExitStatus,
    stdout: String,
    stderr: String,
}

impl CapturedOutput {
    fn assert_redacted(&self, forbidden: &[&str]) {
        for output in [&self.stdout, &self.stderr] {
            for marker in [
                SYNTHETIC_TOKEN,
                BODY_MARKER,
                RAW_ERROR_MARKER,
                CURSOR,
                "Bearer ",
                "postgres://",
                "postgresql://",
            ]
            .into_iter()
            .chain(forbidden.iter().copied())
            {
                assert!(
                    !output.contains(marker),
                    "child output exposed a forbidden value"
                );
            }
        }
    }
}

struct CollectorChild {
    child: Child,
    stdout: JoinHandle<String>,
    stderr: JoinHandle<String>,
    first_complete: Arc<Notify>,
}

impl CollectorChild {
    fn spawn(mut command: Command) -> Self {
        let mut child = safe(command.spawn(), "spawn deployable collector executable");
        let stdout = child.stdout.take().expect("captured child stdout");
        let stderr = child.stderr.take().expect("captured child stderr");
        let first_complete = Arc::new(Notify::new());
        let marker = first_complete.clone();
        Self {
            child,
            stdout: tokio::spawn(drain_output(stdout, Some(marker))),
            stderr: tokio::spawn(drain_output(stderr, None)),
            first_complete,
        }
    }

    async fn wait(mut self) -> CapturedOutput {
        let status = safe(
            safe(
                tokio::time::timeout(CHILD_TIMEOUT, self.child.wait()).await,
                "child exit timeout",
            ),
            "read child exit status",
        );
        CapturedOutput {
            status,
            stdout: safe(self.stdout.await, "drain bounded child stdout"),
            stderr: safe(self.stderr.await, "drain bounded child stderr"),
        }
    }

    async fn interrupt(self) -> CapturedOutput {
        // The readiness conditions are inside the collector's select/sleep,
        // not merely process-spawn completion. Allow signal registration too.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let pid = self.child.id().expect("owned child is still running");
        // SAFETY: this PID belongs to the child spawned and held by this object.
        let result = unsafe { libc::kill(pid as libc::pid_t, libc::SIGINT) };
        assert_eq!(result, 0, "SIGINT delivery to owned child");
        self.wait().await
    }
}

async fn drain_output<R: tokio::io::AsyncRead + Unpin>(
    stream: R,
    first_complete: Option<Arc<Notify>>,
) -> String {
    let mut lines = BufReader::new(stream).lines();
    let mut output = String::new();
    while let Some(line) = safe(lines.next_line().await, "read child output") {
        assert!(
            output.len() + line.len() < 64 * 1024,
            "child output exceeded safe bound"
        );
        if line.starts_with("slack-collect: cycle=1 state=complete")
            && let Some(marker) = &first_complete
        {
            marker.notify_one();
        }
        output.push_str(&line);
        output.push('\n');
    }
    output
}

async fn run_command(command: Command) -> CapturedOutput {
    CollectorChild::spawn(command).wait().await
}

#[tokio::test]
async fn executable_synthetic_mode_rejects_unsafe_inputs_before_network_or_db() {
    for endpoint in [
        "https://127.0.0.1:12345/api/",
        "http://localhost:12345/api/",
        "http://example.invalid:12345/api/",
        "http://127.0.0.2:12345/api/",
        "http://[::1]:12345/api/",
        "http://127.1:12345/api/",
        "http://2130706433:12345/api/",
        "http://127.0.0.1/api/",
        "http://127.0.0.1:0/api/",
        "http://127.0.0.1:012345/api/",
        "http://d0-user@127.0.0.1:12345/api/",
        "http://127.0.0.1:12345/api/?D0_QUERY_NOT_FOR_LOGS=1",
        "http://127.0.0.1:12345/api/#D0_FRAGMENT_NOT_FOR_LOGS",
        "http://127.0.0.1:12345/api/../",
        "http://127.0.0.1:12345/other/",
    ] {
        let output = run_command(collector_command(endpoint)).await;
        assert!(!output.status.success(), "unsafe endpoint was accepted");
        assert!(
            output
                .stderr
                .contains("D0 synthetic Slack endpoint is invalid")
        );
        output.assert_redacted(&[
            endpoint,
            "D0_QUERY_NOT_FOR_LOGS",
            "D0_FRAGMENT_NOT_FOR_LOGS",
        ]);
    }

    for mode in [None, Some("production"), Some("D0")] {
        let mut command = collector_command("http://127.0.0.1:12345/api/");
        command.env_remove("SLACKLOGGER_MODE");
        if let Some(mode) = mode {
            command.env("SLACKLOGGER_MODE", mode);
        }
        let output = run_command(command).await;
        assert!(
            !output.status.success(),
            "non-D0 synthetic mode was accepted"
        );
        assert!(output.stderr.contains("SLACKLOGGER_MODE must be d0"));
        output.assert_redacted(&[]);
    }

    for secret_env in ["SLACKLOGGER_SLACK_TOKEN", "SLACKLOGGER_SLACK_TOKEN_FILE"] {
        // The file sentinel does not exist: rejection must not attempt a read.
        for value in ["", "/D0_SECRET_CONFIGURATION_NOT_FOR_LOGS"] {
            let mut command = collector_command("http://127.0.0.1:12345/api/");
            command.env(secret_env, value);
            let output = run_command(command).await;
            assert!(
                !output.status.success(),
                "conflicting secret config was accepted"
            );
            assert!(output.stderr.contains("rejects Slack secret configuration"));
            output.assert_redacted(&["D0_SECRET_CONFIGURATION_NOT_FOR_LOGS"]);
        }
    }
    let mut command = collector_command("http://127.0.0.1:12345/api/");
    command
        .env(
            "SLACKLOGGER_SLACK_TOKEN",
            "D0_SECRET_CONFIGURATION_NOT_FOR_LOGS",
        )
        .env(
            "SLACKLOGGER_SLACK_TOKEN_FILE",
            "/D0_SECRET_CONFIGURATION_NOT_FOR_LOGS",
        );
    let output = run_command(command).await;
    assert!(!output.status.success());
    assert!(output.stderr.contains("rejects Slack secret configuration"));
    output.assert_redacted(&["D0_SECRET_CONFIGURATION_NOT_FOR_LOGS"]);

    for (team, workspace, channel) in [
        ("T_SYN_B", WORKSPACE, CHANNEL),
        ("T_NON_SYNTHETIC", WORKSPACE, CHANNEL),
        ("T_SYN_A", "33333333-3333-4333-8333-333333333333", CHANNEL),
        ("T_SYN_A", WORKSPACE, "44444444-4444-4444-8444-444444444444"),
    ] {
        let mut command = cli_base();
        command.args([
            "slack-collect",
            "--team-id",
            team,
            "--archive-workspace-id",
            workspace,
            "--archive-channel-id",
            channel,
            "--d0-synthetic-slack-base-url",
            "http://127.0.0.1:12345/api/",
        ]);
        let output = run_command(command).await;
        assert!(!output.status.success(), "non-fixture mapping was accepted");
        assert!(output.stderr.contains("requires fixture-A target"));
        output.assert_redacted(&[]);
    }

    for args in [
        vec!["--interval-seconds", "0"],
        vec!["--interval-seconds", "3601"],
        vec!["--overlap-seconds", "3601"],
        vec!["--max-cycles", "0"],
        vec!["--max-cycles", "100001"],
        vec!["--once", "--max-cycles", "2"],
        vec!["--oldest", "bad-timestamp"],
        vec!["--token", "D0_ARGUMENT_SECRET_NOT_FOR_LOGS"],
    ] {
        // Construct without the default interval flag so parser rejection is
        // not merely a duplicate-option error.
        let mut command = cli_base();
        command
            .args([
                "slack-collect",
                "--team-id",
                "T_SYN_A",
                "--archive-workspace-id",
                WORKSPACE,
                "--archive-channel-id",
                CHANNEL,
                "--d0-synthetic-slack-base-url",
                "http://127.0.0.1:12345/api/",
            ])
            .args(args);
        let output = run_command(command).await;
        assert!(
            !output.status.success(),
            "invalid collector option was accepted"
        );
        output.assert_redacted(&["D0_ARGUMENT_SECRET_NOT_FOR_LOGS"]);
    }

    let mut command = cli_base();
    command.args([
        "slack-probe",
        "--team-id",
        "T_SYN_A",
        "--d0-synthetic-slack-base-url",
        "http://127.0.0.1:12345/api/",
    ]);
    let output = run_command(command).await;
    assert!(
        !output.status.success(),
        "synthetic endpoint escaped collector-only CLI scope"
    );
    assert!(output.stderr.contains("unexpected argument"));
    output.assert_redacted(&[]);

    // A syntactically valid opt-in still fails before HTTP if no DB mapping can
    // be loaded. No listener task is needed to observe the absence of requests.
    let listener = safe(
        std::net::TcpListener::bind("127.0.0.1:0"),
        "bind ephemeral no-request witness",
    );
    safe(
        listener.set_nonblocking(true),
        "set no-request witness nonblocking",
    );
    let endpoint = format!(
        "http://{}/api/",
        safe(listener.local_addr(), "witness address")
    );
    let output = run_command(collector_command(&endpoint)).await;
    assert!(!output.status.success());
    assert!(output.stderr.contains("slacklogger: DATABASE_URL"));
    output.assert_redacted(&[&endpoint]);
    assert!(
        matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
        "HTTP occurred before DB mapping validation"
    );
}

fn pg17_options(owner_url: &str, app_url: &str) -> Option<(PgConnectOptions, PgConnectOptions)> {
    let owner = PgConnectOptions::from_str(owner_url).ok()?;
    let app = PgConnectOptions::from_str(app_url).ok()?;
    let exact = [&owner, &app].into_iter().all(|options| {
        options.get_socket().is_none()
            && options.get_host() == "127.0.0.1"
            && options.get_port() == 55433
            && options.get_database() == Some("slacklogger_tde_test")
    }) && owner.get_username() == "slacklogger_owner"
        && app.get_username() == "slacklogger_app";
    exact.then(|| {
        (
            owner.disable_statement_logging(),
            app.disable_statement_logging(),
        )
    })
}

#[test]
fn executable_db_url_guard_rejects_ordinary_or_overridden_endpoints_without_connecting() {
    let owner = "postgres://slacklogger_owner@127.0.0.1:55433/slacklogger_tde_test";
    let app = "postgres://slacklogger_app@127.0.0.1:55433/slacklogger_tde_test";
    assert!(pg17_options(owner, app).is_some());
    for invalid in [
        "not-a-db-url".to_owned(),
        app.replace("127.0.0.1", "localhost"),
        app.replace("127.0.0.1", "192.0.2.1"),
        app.replace("55433", "55432"),
        app.replace("slacklogger_tde_test", "slacklogger_tde_dev"),
        app.replace("slacklogger_app", "slacklogger_owner"),
        format!("{app}?host=%2Ftmp"),
        format!("{app}?host=192.0.2.1"),
        format!("{app}?port=5432"),
        format!("{app}?dbname=slacklogger_tde_dev"),
        format!("{app}?user=slacklogger_owner"),
    ] {
        assert!(
            pg17_options(owner, &invalid).is_none(),
            "non-exact application DB options were accepted"
        );
    }
    assert!(pg17_options(app, app).is_none());
}

fn require_private_linux_network() {
    assert!(
        std::env::var("SLACKLOGGER_MODE").as_deref() == Ok("d0"),
        "DB harness requires D0 mode"
    );
    assert!(
        std::env::var(ISOLATED_OPT_IN).as_deref() == Ok("1"),
        "DB harness requires explicit fresh isolated-lane opt-in"
    );
    // Shared admission check, also used by the other DB harness targets. On
    // non-Linux it always refuses, and the panic below keeps its message.
    let admission = d0_isolation::require();
    #[cfg(target_os = "linux")]
    {
        if let Err(code) = admission {
            panic!("D0 isolation admission refused: {code}");
        }
        let interfaces = safe(
            std::fs::read_to_string("/proc/net/dev"),
            "read private network interfaces",
        );
        let names: Vec<_> = interfaces
            .lines()
            .skip(2)
            .filter_map(|line| line.split_once(':').map(|(name, _)| name.trim()))
            .collect();
        assert!(
            names == ["lo"],
            "DB harness requires loopback-only private networking"
        );
        let routes = safe(
            std::fs::read_to_string("/proc/net/route"),
            "read private network routes",
        );
        assert!(
            routes
                .lines()
                .skip(1)
                .all(|line| line.split_whitespace().next() == Some("lo")),
            "DB harness refuses non-loopback routes"
        );
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = admission;
        panic!("DB harness runs only in the sole WSL owner's private Linux namespace");
    }
}

#[test]
#[ignore = "metadata-only admission; sole WSL owner launcher proof required"]
fn executable_isolation_admission_only() {
    require_private_linux_network();
    for port in [55433, 18200, 18201, 8080] {
        let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port));
        assert!(listener.is_ok(), "admission requires empty test ports");
    }
}

#[derive(Clone)]
struct Observation {
    method: &'static str,
    oldest: Option<SlackTs>,
    latest: Option<SlackTs>,
    cursor: Option<String>,
    thread_ts: Option<SlackTs>,
}

const LATE_REPLY_SCAN: &str = "late_reply_scan";

enum HistoryStep {
    Page {
        messages: Vec<Value>,
        next: Option<&'static str>,
    },
    Fail,
    Redirect,
    Block,
}

struct HttpScript {
    history: Mutex<VecDeque<HistoryStep>>,
    replies: Vec<Value>,
    observations: Mutex<Vec<Observation>>,
    invalid_requests: AtomicUsize,
    blocked: Notify,
    release_block: Notify,
}

struct MockHttp {
    base_url: String,
    state: Arc<HttpScript>,
    server: JoinHandle<()>,
}

impl MockHttp {
    async fn start(history: Vec<HistoryStep>, replies: Vec<Value>) -> Self {
        let listener = safe(
            tokio::net::TcpListener::bind("127.0.0.1:0").await,
            "bind ephemeral synthetic Slack HTTP",
        );
        let address = safe(listener.local_addr(), "mock HTTP listener address");
        let state = Arc::new(HttpScript {
            history: Mutex::new(history.into()),
            replies,
            observations: Mutex::new(Vec::new()),
            invalid_requests: AtomicUsize::new(0),
            blocked: Notify::new(),
            release_block: Notify::new(),
        });
        let router = Router::new()
            .route("/api/auth.test", post(mock_handler))
            .route("/api/conversations.info", get(mock_handler))
            .route("/api/conversations.history", get(mock_handler))
            .route("/api/conversations.replies", get(mock_handler))
            .fallback(mock_handler)
            .with_state(state.clone());
        let server = tokio::spawn(async move {
            safe(
                axum::serve(listener, router).await,
                "ephemeral HTTP server ended unexpectedly",
            );
        });
        Self {
            base_url: format!("http://{address}/api/"),
            state,
            server,
        }
    }

    fn observations(&self, method: &str) -> Vec<Observation> {
        safe(
            self.state.observations.lock(),
            "read synthetic request observations",
        )
        .iter()
        .filter(|request| request.method == method)
        .cloned()
        .collect()
    }

    fn assert_clean(&self) {
        assert_eq!(
            self.state.invalid_requests.load(Ordering::SeqCst),
            0,
            "mock saw an unexpected route, credential or request"
        );
    }

    async fn stop(mut self) {
        self.state.release_block.notify_one();
        self.server.abort();
        let result = (&mut self.server).await;
        assert!(
            result.is_ok() || result.is_err_and(|error| error.is_cancelled()),
            "ephemeral mock server task failed"
        );
    }
}

impl Drop for MockHttp {
    fn drop(&mut self) {
        self.state.release_block.notify_one();
        self.server.abort();
    }
}

async fn mock_handler(
    State(state): State<Arc<HttpScript>>,
    OriginalUri(uri): OriginalUri,
    Query(query): Query<BTreeMap<String, String>>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    let endpoint = match uri.path() {
        "/api/auth.test" => "auth.test",
        "/api/conversations.info" => "conversations.info",
        "/api/conversations.history" => "conversations.history",
        "/api/conversations.replies" => "conversations.replies",
        _ => "unexpected",
    };
    let expected_auth = format!("Bearer {SYNTHETIC_TOKEN}");
    let auth_ok = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        == Some(expected_auth.as_str());
    let query_ok = query.keys().all(|key| {
        [
            "channel",
            "limit",
            "cursor",
            "oldest",
            "latest",
            "inclusive",
            "ts",
        ]
        .contains(&key.as_str())
    });
    let method_ok = if endpoint == "auth.test" {
        method == Method::POST
    } else {
        method == Method::GET
    };
    let channel_ok =
        endpoint == "auth.test" || query.get("channel").map(String::as_str) == Some("C_SYN_A");
    if endpoint == "unexpected"
        || !auth_ok
        || !query_ok
        || !method_ok
        || !channel_ok
        || uri.scheme().is_some()
    {
        state.invalid_requests.fetch_add(1, Ordering::SeqCst);
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok":false,"error":"synthetic_request_rejected"})),
        )
            .into_response();
    }
    let oldest = query
        .get("oldest")
        .and_then(|value| SlackTs::parse(value).ok());
    let latest = query
        .get("latest")
        .and_then(|value| SlackTs::parse(value).ok());
    // After a window's history is complete, the collector scans older parents for
    // late replies: one full-size history page over the lookback that ends at the
    // window's oldest. Only that exact shape is accepted, and it is recorded
    // apart from the window's own history requests.
    if endpoint == "conversations.history"
        && query.get("limit") == Some(&MAX_HISTORY_PAGE_LIMIT.to_string())
    {
        let lookback = oldest
            .as_ref()
            .zip(latest.as_ref())
            .map(|(floor, end)| end.micros() - floor.micros());
        if lookback != Some(LATE_THREAD_LOOKBACK_SECONDS * 1_000_000)
            || query.get("inclusive").map(String::as_str) != Some("false")
            || query.contains_key("cursor")
        {
            state.invalid_requests.fetch_add(1, Ordering::SeqCst);
            return StatusCode::BAD_REQUEST.into_response();
        }
        safe(state.observations.lock(), "record synthetic HTTP metadata").push(Observation {
            method: LATE_REPLY_SCAN,
            oldest,
            latest,
            cursor: None,
            thread_ts: None,
        });
        return Json(page(vec![], None)).into_response();
    }
    if endpoint.starts_with("conversations.")
        && endpoint != "conversations.info"
        && (oldest.is_none()
            || latest.is_none()
            || query.get("inclusive").map(String::as_str) != Some("false")
            || query.get("limit").map(String::as_str) != Some("100"))
    {
        state.invalid_requests.fetch_add(1, Ordering::SeqCst);
        return StatusCode::BAD_REQUEST.into_response();
    }
    safe(state.observations.lock(), "record synthetic HTTP metadata").push(Observation {
        method: endpoint,
        oldest,
        latest,
        cursor: query.get("cursor").cloned(),
        thread_ts: query.get("ts").and_then(|value| SlackTs::parse(value).ok()),
    });
    match endpoint {
        "auth.test" => Json(json!({"ok":true,"team_id":"T_SYN_A","url":"https://d0-synthetic.slack.com/"})).into_response(),
        "conversations.info" => Json(json!({"ok":true,"context_team_id":"T_SYN_A","channel":{
            "id":"C_SYN_A","is_private":false,"is_im":false,"is_mpim":false,"is_channel":true,"is_member":true,
            "is_archived":false,"is_shared":false,"is_ext_shared":false,"is_org_shared":false,"is_group":false
        }})).into_response(),
        "conversations.replies" => Json(page(state.replies.clone(), None)).into_response(),
        "conversations.history" => {
            let step = safe(state.history.lock(), "read bounded synthetic HTTP script").pop_front();
            match step {
                Some(HistoryStep::Page { messages, next }) => Json(page(messages, next)).into_response(),
                Some(HistoryStep::Fail) => (StatusCode::INTERNAL_SERVER_ERROR, RAW_ERROR_MARKER).into_response(),
                Some(HistoryStep::Redirect) => (StatusCode::FOUND, [("location", "/private-d0-file")], RAW_ERROR_MARKER).into_response(),
                Some(HistoryStep::Block) => {
                    state.blocked.notify_one();
                    // The actual collector is blocked in production reqwest.
                    // Its process SIGINT must cancel that request and exit.
                    state.release_block.notified().await;
                    StatusCode::SERVICE_UNAVAILABLE.into_response()
                }
                None => {
                    state.invalid_requests.fetch_add(1, Ordering::SeqCst);
                    StatusCode::BAD_REQUEST.into_response()
                }
            }
        }
        _ => unreachable!(),
    }
}

fn page(messages: Vec<Value>, next: Option<&str>) -> Value {
    json!({"ok":true,"messages":messages,"has_more":next.is_some(),"response_metadata":{"next_cursor":next.unwrap_or("")}})
}

fn synthetic_messages(seconds: i64, private_url: &str) -> (Value, Value, Value, String) {
    let parent_ts = format!("{}.000001", seconds - 30);
    let reply_ts = format!("{}.000001", seconds - 20);
    let extra_ts = format!("{}.000001", seconds - 10);
    let parent = json!({"type":"message","user":"U_SYN_A","text":BODY_MARKER,"ts":parent_ts,"thread_ts":parent_ts,"channel":"C_SYN_A","team":"T_SYN_A","reply_count":1,"files":[{"id":"F_SYN_COLLECTOR_HTTP","name":"d0-metadata-only.txt","mimetype":"text/plain","size":42,"url_private":private_url,"url_private_download":private_url}]});
    let reply = json!({"type":"message","user":"U_SYN_A","text":BODY_MARKER,"ts":reply_ts,"thread_ts":parent_ts,"channel":"C_SYN_A","team":"T_SYN_A"});
    let extra = json!({"type":"message","user":"U_SYN_A","text":BODY_MARKER,"ts":extra_ts,"thread_ts":parent_ts,"channel":"C_SYN_A","team":"T_SYN_A"});
    (parent, reply, extra, parent_ts)
}

#[test]
fn http_harness_fixture_preparation_has_no_held_or_unmapped_records() {
    // Fixture preparation only, not executable/HTTP/DB runtime evidence.
    let fixture = synthetic_fixture();
    let mapping = safe(
        archive_sources::ImportMapping::single(
            fixture.workspace_a,
            fixture.channel_a,
            "T_SYN_A",
            "C_SYN_A",
        ),
        "prepare fixed fixture-A parser mapping",
    );
    let (parent, reply, extra, _) =
        synthetic_messages(1_700_000_600, "http://127.0.0.1:12345/private-d0-file");
    for (records, expected) in [
        (vec![parent.clone()], 1),
        (vec![parent, reply], 2),
        (vec![extra], 1),
    ] {
        let payload = safe(
            serde_json::to_vec(&page(records, None)),
            "encode synthetic test fixture",
        );
        let provenance = safe(
            archive_sources::ImportProvenance::new(
                "synthetic:collector-http-preparation",
                "2026-10-02T00:00:00Z",
                archive_core::SourceKind::History,
            ),
            "prepare synthetic fixture provenance",
        );
        let batch = safe(
            archive_sources::ImportParser::default().parse(
                &payload,
                &mapping,
                archive_core::SourceKind::History,
                provenance,
            ),
            "parse the HTTP harness fixture",
        );
        assert!(
            batch.held.is_empty(),
            "HTTP fixture unexpectedly holds records"
        );
        assert_eq!(batch.events.len(), expected);
        assert!(batch.report.coverage.complete);
    }
}

fn child_for_db(app_url: &str, mock: &MockHttp, oldest: &SlackTs, extras: &[&str]) -> Command {
    child_for_db_with_interval(app_url, mock, oldest, "1", extras)
}

fn child_for_db_with_interval(
    app_url: &str,
    mock: &MockHttp,
    oldest: &SlackTs,
    interval: &str,
    extras: &[&str],
) -> Command {
    let mut command = collector_command(&mock.base_url);
    command
        .env("DATABASE_URL", app_url)
        .env("CURSOR_SIGNING_KEY", "53".repeat(32))
        .args(["--oldest", oldest.as_str(), "--interval-seconds", interval])
        .args(extras);
    command
}

async fn assert_child(
    command: Command,
    mock: &MockHttp,
    app_url: &str,
    succeeds: bool,
) -> CapturedOutput {
    let output = run_command(command).await;
    assert!(
        output.status.success() == succeeds,
        "deployable collector child exit status differed from expectation"
    );
    output.assert_redacted(&[app_url, &mock.base_url, "/private-d0-file"]);
    mock.assert_clean();
    output
}

async fn state_snapshot(pool: &PgPool) -> (CollectorState, i64) {
    let fixture = synthetic_fixture();
    let row = safe(sqlx::query("SELECT state_json, fence_epoch FROM collector_channel_state WHERE workspace_id=$1 AND channel_id=$2")
        .bind(fixture.workspace_a).bind(fixture.channel_a).fetch_one(pool).await, "read synthetic collector state");
    let value: Value = safe(row.try_get("state_json"), "read state JSON column");
    let state: CollectorState = safe(
        serde_json::from_value(value),
        "decode content-free collector state",
    );
    safe(state.validate(), "validate synthetic collector state");
    (
        state,
        safe(row.try_get("fence_epoch"), "read synthetic fence epoch"),
    )
}

async fn checkpoint(pool: &PgPool, window: &PendingWindow) -> (Option<String>, String) {
    let fixture = synthetic_fixture();
    let row = safe(sqlx::query("SELECT next_cursor, state FROM ingest_checkpoints WHERE workspace_id=$1 AND channel_id=$2 AND checkpoint_key=$3")
        .bind(fixture.workspace_a).bind(fixture.channel_a).bind(window.scope_key()).fetch_one(pool).await, "read synthetic page checkpoint");
    (
        safe(row.try_get("next_cursor"), "read synthetic cursor"),
        safe(row.try_get("state"), "read checkpoint state"),
    )
}

async fn assert_counts(pool: &PgPool, messages: i64) {
    let fixture = synthetic_fixture();
    let count: i64 = safe(
        sqlx::query_scalar("SELECT count(*) FROM messages WHERE workspace_id=$1 AND channel_id=$2")
            .bind(fixture.workspace_a)
            .bind(fixture.channel_a)
            .fetch_one(pool)
            .await,
        "count synthetic unique messages",
    );
    assert_eq!(
        count, messages,
        "overlap/restart must not multiply natural keys"
    );
    let files: i64 = safe(sqlx::query_scalar("SELECT count(*) FROM files WHERE workspace_id=$1 AND slack_file_id='F_SYN_COLLECTOR_HTTP' AND name='d0-metadata-only.txt' AND mime_type='text/plain' AND size_bytes=42 AND state='pending' AND object_ref IS NULL")
        .bind(fixture.workspace_a).fetch_one(pool).await, "count metadata-only synthetic attachment");
    assert_eq!(
        files, 1,
        "attachment must remain metadata-only, not fetched/ready"
    );
}

fn assert_request_window(request: &Observation, window: &PendingWindow, cursor: Option<&str>) {
    assert!(
        request.oldest.as_ref() == Some(window.oldest()),
        "restart changed fixed oldest bound"
    );
    assert!(
        request.latest.as_ref() == Some(window.latest()),
        "restart changed fixed latest bound"
    );
    assert!(
        request.cursor.as_deref() == cursor,
        "restart lost committed page cursor"
    );
}

async fn assert_no_api() {
    // No API is started by this harness. Binding and immediately dropping this
    // witness also refuses a namespace where the fixed API port is occupied.
    drop(safe(
        tokio::net::TcpListener::bind("127.0.0.1:8080").await,
        "collector proof requires API absent",
    ));
}

#[tokio::test]
#[ignore = "requires fresh isolated private-network PG17/pg_tde; sole WSL owner only"]
async fn executable_http_pgstore_cycles_restart_fence_and_sigint() {
    require_private_linux_network(); // Must precede all DB or mock connections.
    let owner_url = safe(
        std::env::var("TEST_DATABASE_URL"),
        "dedicated owner test URL is required",
    );
    let app_url = safe(
        std::env::var("TEST_APP_DATABASE_URL"),
        "dedicated app test URL is required",
    );
    let (owner_options, app_options) = pg17_options(&owner_url, &app_url)
        .expect("exact private PG17 test database and separate roles required");
    assert_no_api().await;
    let owner = safe(
        PgPoolOptions::new()
            .max_connections(2)
            .acquire_timeout(Duration::from_secs(5))
            .connect_with(owner_options)
            .await,
        "connect isolated owner DB",
    );
    let tde_ready: bool = safe(sqlx::query_scalar("SELECT current_setting('server_version_num')::int >= 170000 AND current_setting('server_version_num')::int < 180000 AND current_setting('default_table_access_method') = 'tde_heap' AND EXISTS (SELECT 1 FROM pg_extension WHERE extname='pg_tde')")
        .fetch_one(&owner).await, "check isolated PG17 TDE profile");
    assert!(
        tde_ready,
        "DB harness refuses non-PG17 or plaintext/default-non-TDE profile"
    );
    let has_schema: bool = safe(
        sqlx::query_scalar("SELECT to_regclass('public.workspaces') IS NOT NULL")
            .fetch_one(&owner)
            .await,
        "check pre-migration lane freshness",
    );
    if has_schema {
        let existing: i64 = safe(
            sqlx::query_scalar(
                "SELECT (SELECT count(*) FROM workspaces) + (SELECT count(*) FROM principals)",
            )
            .fetch_one(&owner)
            .await,
            "read pre-migration lane freshness",
        );
        assert_eq!(
            existing, 0,
            "existing data must be rejected before migration; never reset a lane"
        );
    }
    safe(
        PgStore::migrate(&owner).await,
        "migrate only isolated PG17 test DB",
    );
    let encrypted: i64 = safe(sqlx::query_scalar("SELECT count(*) FROM pg_class c JOIN pg_am a ON a.oid=c.relam JOIN pg_namespace n ON n.oid=c.relnamespace WHERE n.nspname='public' AND c.relname IN ('messages','files','collector_channel_state') AND a.amname='tde_heap'")
        .fetch_one(&owner).await, "check collector proof table encryption");
    assert_eq!(encrypted, 3, "collector proof tables must use tde_heap");
    let existing: i64 = safe(
        sqlx::query_scalar("SELECT count(*) FROM workspaces")
            .fetch_one(&owner)
            .await,
        "check fresh unseeded test lane",
    );
    assert_eq!(
        existing, 0,
        "fresh lane required; preexisting fixture/data is never reset"
    );
    let app = safe(
        PgPoolOptions::new()
            .max_connections(4)
            .acquire_timeout(Duration::from_secs(5))
            .connect_with(app_options)
            .await,
        "connect isolated nonowner app DB",
    );
    let mut store = safe(
        PgStore::new(app, vec![0x53; 32]),
        "construct app-role collector store",
    );
    let app_safe: bool = safe(sqlx::query_scalar("SELECT current_user::text='slacklogger_app' AND NOT rolsuper AND NOT rolbypassrls AND NOT EXISTS (SELECT 1 FROM pg_class WHERE relname='messages' AND relowner=pg_roles.oid) FROM pg_roles WHERE rolname=current_user")
        .fetch_one(store.pool()).await, "check nonowner nonsuperuser application role");
    assert!(
        app_safe,
        "collector proof requires nonowner nonsuperuser app role"
    );
    let fixture = synthetic_fixture();
    let target = safe(
        CollectorTarget::new(fixture.workspace_a, fixture.channel_a, "T_SYN_A", "C_SYN_A"),
        "fixed synthetic collector target",
    );
    let seconds = chrono::Utc::now().timestamp();
    let oldest = safe(
        SlackTs::parse(&format!("{}.000001", seconds - 3600)),
        "near-now synthetic bootstrap timestamp",
    );

    // Missing and disabled DB mappings must fail before auth.test, even when
    // the endpoint syntax and fixed fixture identities are valid.
    let guard_mock = MockHttp::start(vec![], vec![]).await;
    let missing = assert_child(
        child_for_db(&app_url, &guard_mock, &oldest, &["--once"]),
        &guard_mock,
        &app_url,
        false,
    )
    .await;
    assert!(missing.stderr.contains("mapping is not configured"));
    safe(sqlx::query("INSERT INTO workspaces(id,slack_team_id,display_name,state) VALUES($1,'T_SYN_A','D0 executable HTTP collector','enabled')")
        .bind(fixture.workspace_a).execute(&owner).await, "seed only new fixture-A workspace");
    safe(sqlx::query("INSERT INTO channels(id,workspace_id,slack_channel_id,name,kind,archived,collected) VALUES($1,$2,'C_SYN_A','d0-collector-http','public',false,true)")
        .bind(fixture.channel_a).bind(fixture.workspace_a).execute(&owner).await, "seed only fixture-A channel");
    safe(sqlx::query("INSERT INTO collection_targets(workspace_id,channel_id,approved_scope,enabled) VALUES($1,$2,'messages',false)")
        .bind(fixture.workspace_a).bind(fixture.channel_a).execute(&owner).await, "seed disabled synthetic target for guard check");
    let disabled = assert_child(
        child_for_db(&app_url, &guard_mock, &oldest, &["--once"]),
        &guard_mock,
        &app_url,
        false,
    )
    .await;
    assert!(disabled.stderr.contains("mapping is not approved"));
    assert!(
        guard_mock.observations("auth.test").is_empty(),
        "source contacted before target validation"
    );
    safe(
        sqlx::query(
            "UPDATE collection_targets SET enabled=true WHERE workspace_id=$1 AND channel_id=$2",
        )
        .bind(fixture.workspace_a)
        .bind(fixture.channel_a)
        .execute(&owner)
        .await,
        "enable only the owned synthetic target",
    );
    safe(
        sqlx::query("UPDATE workspaces SET slack_team_id='T_SYN_MISMATCH' WHERE id=$1")
            .bind(fixture.workspace_a)
            .execute(&owner)
            .await,
        "set owned synthetic workspace mismatch",
    );
    let mismatch = assert_child(
        child_for_db(&app_url, &guard_mock, &oldest, &["--once"]),
        &guard_mock,
        &app_url,
        false,
    )
    .await;
    assert!(mismatch.stderr.contains("mapping is not approved"));
    safe(
        sqlx::query("UPDATE workspaces SET slack_team_id='T_SYN_A' WHERE id=$1")
            .bind(fixture.workspace_a)
            .execute(&owner)
            .await,
        "restore owned synthetic workspace mapping",
    );
    safe(
        sqlx::query(
            "UPDATE channels SET slack_channel_id='C_SYN_MISMATCH' WHERE workspace_id=$1 AND id=$2",
        )
        .bind(fixture.workspace_a)
        .bind(fixture.channel_a)
        .execute(&owner)
        .await,
        "set owned synthetic channel mismatch",
    );
    let mismatch = assert_child(
        child_for_db(&app_url, &guard_mock, &oldest, &["--once"]),
        &guard_mock,
        &app_url,
        false,
    )
    .await;
    assert!(mismatch.stderr.contains("mapping is not approved"));
    safe(
        sqlx::query(
            "UPDATE channels SET slack_channel_id='C_SYN_A' WHERE workspace_id=$1 AND id=$2",
        )
        .bind(fixture.workspace_a)
        .bind(fixture.channel_a)
        .execute(&owner)
        .await,
        "restore owned synthetic channel mapping",
    );
    assert!(guard_mock.observations("auth.test").is_empty());
    let state_rows: i64 = safe(
        sqlx::query_scalar(
            "SELECT count(*) FROM collector_channel_state WHERE workspace_id=$1 AND channel_id=$2",
        )
        .bind(fixture.workspace_a)
        .bind(fixture.channel_a)
        .fetch_one(&owner)
        .await,
        "read guard-only synthetic state count",
    );
    assert_eq!(
        state_rows, 0,
        "invalid DB mappings must fail before acquiring state/fence"
    );
    guard_mock.stop().await;

    let attachment_canary = MockHttp::start(vec![], vec![]).await;
    let private_url = format!(
        "{}private-d0-file",
        attachment_canary
            .base_url
            .strip_suffix("api/")
            .expect("fixed mock base path")
    );
    let (parent, reply, extra, parent_ts) = synthetic_messages(seconds, &private_url);
    // All private attachment URLs point at another owned loopback canary,
    // never a real Slack/external host.
    let cycles = MockHttp::start(
        vec![
            HistoryStep::Page {
                messages: vec![parent.clone()],
                next: None,
            },
            HistoryStep::Page {
                messages: vec![parent.clone()],
                next: None,
            },
        ],
        vec![parent.clone(), reply.clone()],
    )
    .await;
    let output = assert_child(
        child_for_db(&app_url, &cycles, &oldest, &["--max-cycles", "2"]),
        &cycles,
        &app_url,
        true,
    )
    .await;
    assert_eq!(
        output.stdout.matches("state=complete watermark=").count(),
        2
    );
    assert!(output.stdout.contains("stopped cycles=2"));
    let history = cycles.observations("conversations.history");
    assert_eq!(history.len(), 2);
    assert!(history[0].oldest.as_ref() == Some(&oldest));
    assert!(
        history[1].oldest.as_ref().expect("overlap oldest").micros()
            == history[0]
                .latest
                .as_ref()
                .expect("first fixed end")
                .micros()
                - 600_000_000,
        "second HTTP window must overlap by exactly ten minutes"
    );
    assert!(history[1].latest > history[0].latest);
    let scans = cycles.observations(LATE_REPLY_SCAN);
    assert_eq!(
        scans.len(),
        2,
        "each completed window scans for late replies once"
    );
    for (scan, window) in scans.iter().zip(&history) {
        assert!(
            scan.latest == window.oldest,
            "late reply scan must end where its window starts"
        );
    }
    assert_eq!(cycles.observations("auth.test").len(), 2);
    assert_eq!(cycles.observations("conversations.info").len(), 2);
    let replies = cycles.observations("conversations.replies");
    assert_eq!(replies.len(), 2);
    for (reply_request, history_request) in replies.iter().zip(&history) {
        assert!(
            reply_request.thread_ts.as_ref().map(SlackTs::as_str) == Some(parent_ts.as_str()),
            "production HTTP replies lost root mapping"
        );
        assert!(
            reply_request.oldest == history_request.oldest
                && reply_request.latest == history_request.latest,
            "production HTTP replies changed window bounds"
        );
    }
    let (completed, _) = state_snapshot(store.pool()).await;
    assert!(completed.watermark() == history[1].latest.as_ref());
    assert!(completed.pending_window().is_none());
    assert_counts(store.pool(), 2).await;
    cycles.stop().await;

    tokio::time::sleep(Duration::from_secs(1)).await;
    let once = MockHttp::start(
        vec![HistoryStep::Page {
            messages: vec![parent.clone()],
            next: None,
        }],
        vec![parent.clone(), reply],
    )
    .await;
    let output = assert_child(
        child_for_db(&app_url, &once, &oldest, &["--once"]),
        &once,
        &app_url,
        true,
    )
    .await;
    assert!(output.stdout.contains("stopped cycles=1"));
    assert_eq!(once.observations("conversations.history").len(), 1);
    let (before_failure, _) = state_snapshot(store.pool()).await;
    assert!(before_failure.pending_window().is_none());
    assert_counts(store.pool(), 2).await;
    once.stop().await;

    tokio::time::sleep(Duration::from_secs(1)).await;
    let failure = MockHttp::start(
        vec![
            HistoryStep::Page {
                messages: vec![extra.clone()],
                next: Some(CURSOR),
            },
            HistoryStep::Fail,
        ],
        vec![],
    )
    .await;
    let output = assert_child(
        child_for_db(&app_url, &failure, &oldest, &["--once"]),
        &failure,
        &app_url,
        false,
    )
    .await;
    assert!(output.stderr.contains("reserved window remains resumable"));
    let (failed, _) = state_snapshot(store.pool()).await;
    assert!(failed.watermark() == before_failure.watermark());
    let window = failed
        .pending_window()
        .expect("HTTP failure preserves reserved window")
        .clone();
    let requests = failure.observations("conversations.history");
    assert_eq!(requests.len(), 2);
    assert_request_window(&requests[0], &window, None);
    assert_request_window(&requests[1], &window, Some(CURSOR));
    let committed_checkpoint = checkpoint(store.pool(), &window).await;
    assert!(committed_checkpoint == (Some(CURSOR.to_owned()), "active".to_owned()));
    assert_counts(store.pool(), 3).await; // Page committed before the HTTP failure.
    failure.stop().await;

    // A separate failed child must neither follow redirects nor mutate the
    // existing pending/checkpoint/watermark. This also proves cursor resume.
    let redirect = MockHttp::start(vec![HistoryStep::Redirect], vec![]).await;
    assert_child(
        child_for_db(&app_url, &redirect, &oldest, &["--once"]),
        &redirect,
        &app_url,
        false,
    )
    .await;
    let (failed_again, _) = state_snapshot(store.pool()).await;
    // The same failure on the same window is only counted on its ledger entry.
    let mut counted = safe(serde_json::to_value(&failed), "encode failed state");
    let last = failed.attempts().len() - 1;
    counted["attempts"][last]["occurrences"] = json!(failed.attempts()[last].occurrences + 1);
    assert!(
        safe(
            serde_json::to_value(&failed_again),
            "encode restarted state"
        ) == counted,
        "failed restart changed durable window state"
    );
    assert!(checkpoint(store.pool(), &window).await == committed_checkpoint);
    assert_request_window(
        &redirect.observations("conversations.history")[0],
        &window,
        Some(CURSOR),
    );
    redirect.stop().await;

    let restart = MockHttp::start(
        vec![HistoryStep::Page {
            messages: vec![extra.clone()],
            next: None,
        }],
        vec![],
    )
    .await;
    assert_child(
        child_for_db(&app_url, &restart, &oldest, &["--once"]),
        &restart,
        &app_url,
        true,
    )
    .await;
    assert_request_window(
        &restart.observations("conversations.history")[0],
        &window,
        Some(CURSOR),
    );
    let (resumed, _) = state_snapshot(store.pool()).await;
    assert!(resumed.watermark() == Some(window.latest()));
    assert!(resumed.pending_window().is_none());
    assert!(checkpoint(store.pool(), &window).await == (None, "complete".to_owned()));
    assert_counts(store.pool(), 3).await;
    restart.stop().await;

    tokio::time::sleep(Duration::from_secs(1)).await;
    let blocked = MockHttp::start(
        vec![
            HistoryStep::Page {
                messages: vec![extra.clone()],
                next: Some(CURSOR),
            },
            HistoryStep::Block,
        ],
        vec![],
    )
    .await;
    let child = CollectorChild::spawn(child_for_db(&app_url, &blocked, &oldest, &[]));
    safe(
        tokio::time::timeout(CHILD_TIMEOUT, blocked.state.blocked.notified()).await,
        "child reached blocked production HTTP after page commit",
    );
    let (interrupted_before, epoch_before) = state_snapshot(store.pool()).await;
    let blocked_window = interrupted_before
        .pending_window()
        .expect("blocked HTTP has reserved window")
        .clone();
    let blocked_checkpoint = checkpoint(store.pool(), &blocked_window).await;
    assert!(blocked_checkpoint == (Some(CURSOR.to_owned()), "active".to_owned()));
    assert!(interrupted_before.watermark() == resumed.watermark());
    // This is a second deployable executable, not a second test-binary fake.
    let fenced = assert_child(
        child_for_db(&app_url, &blocked, &oldest, &["--once"]),
        &blocked,
        &app_url,
        false,
    )
    .await;
    assert!(fenced.stderr.contains("conflict"));
    assert_eq!(
        blocked.observations("auth.test").len(),
        1,
        "second instance must fail before source requests"
    );
    assert!(matches!(
        store.acquire_collector_session(&target).await,
        Err(archive_core::ArchiveError::Conflict)
    ));
    let output = child.interrupt().await;
    assert!(
        output.status.success(),
        "SIGINT in production HTTP failed to shut down cleanly"
    );
    assert!(
        output
            .stdout
            .contains("stopping; pending work remains resumable")
    );
    assert!(output.stdout.contains("stopped cycles=0"));
    output.assert_redacted(&[&app_url, &blocked.base_url]);
    let (interrupted_after, _) = state_snapshot(store.pool()).await;
    assert!(interrupted_after == interrupted_before);
    assert!(checkpoint(store.pool(), &blocked_window).await == blocked_checkpoint);
    let session = safe(
        store.acquire_collector_session(&target).await,
        "SIGINT released collector session lock",
    );
    let epoch_before = safe(
        u64::try_from(epoch_before),
        "positive prior synthetic fence epoch",
    );
    assert!(session.fence().epoch() > epoch_before);
    let old_fence = safe(
        archive_sources::CollectorFence::new(&target, epoch_before),
        "previous synthetic fence",
    );
    assert!(matches!(
        store.load(&target, old_fence).await,
        Err(archive_sources::CollectorPersistenceError::StaleFence)
    ));
    assert!(matches!(
        store.persist(&interrupted_before, old_fence).await,
        Err(archive_sources::CollectorPersistenceError::StaleFence)
    ));
    safe(
        session.release().await,
        "release post-SIGINT verification session",
    );
    blocked.assert_clean();
    blocked.stop().await;

    // Restart the interrupted window in another real process, then interrupt
    // its actual interval sleep. A 1-hour configured delay removes a timing
    // race on slow TDE hosts; SIGINT avoids any real 1-hour/5-minute wait.
    let sleeping = MockHttp::start(
        vec![HistoryStep::Page {
            messages: vec![extra],
            next: None,
        }],
        vec![],
    )
    .await;
    let child = CollectorChild::spawn(child_for_db_with_interval(
        &app_url,
        &sleeping,
        &oldest,
        "3600",
        &[],
    ));
    safe(
        tokio::time::timeout(CHILD_TIMEOUT, child.first_complete.notified()).await,
        "child completed cycle before interval sleep",
    );
    let (sleep_before, _) = state_snapshot(store.pool()).await;
    assert!(sleep_before.watermark() == Some(blocked_window.latest()));
    assert!(sleep_before.pending_window().is_none());
    assert_eq!(sleep_before.config().interval(), Duration::from_secs(3600));
    assert_request_window(
        &sleeping.observations("conversations.history")[0],
        &blocked_window,
        Some(CURSOR),
    );
    assert!(checkpoint(store.pool(), &blocked_window).await == (None, "complete".to_owned()));
    let output = child.interrupt().await;
    assert!(
        output.status.success(),
        "SIGINT during actual interval sleep failed"
    );
    assert!(output.stdout.contains("stopping after cycle"));
    assert!(output.stdout.contains("stopped cycles=1"));
    output.assert_redacted(&[&app_url, &sleeping.base_url]);
    let (sleep_after, _) = state_snapshot(store.pool()).await;
    assert!(sleep_before == sleep_after);
    assert!(sleep_after.watermark().is_some() && sleep_after.pending_window().is_none());
    let session = safe(
        store.acquire_collector_session(&target).await,
        "sleep SIGINT released target lock",
    );
    safe(
        session.release().await,
        "release sleep-SIGINT verification session",
    );
    assert_counts(store.pool(), 3).await;
    sleeping.assert_clean();
    sleeping.stop().await;
    attachment_canary.assert_clean(); // No attachment URL was fetched in any cycle.
    assert!(attachment_canary.observations("auth.test").is_empty());
    attachment_canary.stop().await;
    assert_no_api().await;
    store.pool().close().await;
    owner.close().await;
    // Leave this lane's synthetic rows for evidence; reruns require a new DB.
}
