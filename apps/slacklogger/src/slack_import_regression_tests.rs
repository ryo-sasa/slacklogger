use super::*;
use std::collections::BTreeMap;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    task::JoinHandle,
};

#[path = "../../../tests/support/db_guard.rs"]
mod db_guard;

struct ImportTestDb {
    owner: PgPool,
    store: PgStore,
    workspace_id: Uuid,
    channel_id: Uuid,
    team_id: String,
    author_id: String,
}

async fn import_test_db() -> ImportTestDb {
    let owner_url = env::var("TEST_DATABASE_URL")
        .expect("TEST_DATABASE_URL must point to the disposable synthetic owner database");
    let app_url = env::var("TEST_APP_DATABASE_URL")
        .expect("TEST_APP_DATABASE_URL must point to the disposable synthetic app database");
    db_guard::assert_dedicated_test_databases(&owner_url, &app_url);

    let owner = PgPoolOptions::new()
        .max_connections(4)
        .connect(&owner_url)
        .await
        .expect("synthetic owner database connection");
    PgStore::migrate(&owner)
        .await
        .expect("synthetic owner migrations");

    let workspace_id = Uuid::new_v4();
    let channel_id = Uuid::new_v4();
    let team_id = format!(
        "T_SYN_{}",
        Uuid::new_v4().simple().to_string().to_uppercase()
    );
    let author_id = format!(
        "U_SYN_{}",
        Uuid::new_v4().simple().to_string().to_uppercase()
    );
    sqlx::query(
        "INSERT INTO workspaces (id, slack_team_id, display_name, state)
         VALUES ($1, $2, 'Synthetic orchestration test', 'enabled')",
    )
    .bind(workspace_id)
    .bind(&team_id)
    .execute(&owner)
    .await
    .expect("seed synthetic workspace");
    sqlx::query(
        "INSERT INTO channels (id, workspace_id, slack_channel_id, name, kind, collected)
         VALUES ($1, $2, $3, 'synthetic-orchestration', 'public', true)",
    )
    .bind(channel_id)
    .bind(workspace_id)
    .bind(APPROVED_CHANNEL_ID)
    .execute(&owner)
    .await
    .expect("seed synthetic channel");
    sqlx::query(
        "INSERT INTO collection_targets (workspace_id, channel_id, approved_scope, enabled)
         VALUES ($1, $2, 'messages', true)",
    )
    .bind(workspace_id)
    .bind(channel_id)
    .execute(&owner)
    .await
    .expect("seed synthetic collection target");
    sqlx::query(
        "INSERT INTO slack_users (workspace_id, slack_user_id, display_name, deleted)
         VALUES ($1, $2, 'Synthetic importer', false)",
    )
    .bind(workspace_id)
    .bind(&author_id)
    .execute(&owner)
    .await
    .expect("seed synthetic Slack author");

    let app = PgPoolOptions::new()
        .max_connections(4)
        .connect(&app_url)
        .await
        .expect("synthetic app database connection");
    let store = PgStore::new(app, vec![42; 32]).expect("synthetic store cursor key");
    ImportTestDb {
        owner,
        store,
        workspace_id,
        channel_id,
        team_id,
        author_id,
    }
}

async fn cleanup_import_test_db(db: &ImportTestDb) {
    sqlx::query("DELETE FROM workspaces WHERE id = $1")
        .bind(db.workspace_id)
        .execute(&db.owner)
        .await
        .expect("remove synthetic orchestration workspace");
}

fn test_oldest() -> SlackTs {
    SlackTs::parse("1700000599.000000").expect("test oldest timestamp")
}

fn test_latest() -> SlackTs {
    SlackTs::parse("1700000601.000000").expect("test latest timestamp")
}

fn synthetic_auth_response(team_id: &str) -> serde_json::Value {
    serde_json::json!({
        "ok": true,
        "url": "https://synthetic-workspace.slack.com/",
        "team": "Synthetic Workspace",
        "team_id": team_id,
        "user_id": "U_SYN_TEST"
    })
}

fn synthetic_channel_response(team_id: &str) -> serde_json::Value {
    serde_json::json!({
        "ok": true,
        "context_team_id": team_id,
        "channel": {
            "id": APPROVED_CHANNEL_ID,
            "name": "synthetic-orchestration",
            "team_id": team_id,
            "is_private": false,
            "is_im": false,
            "is_mpim": false,
            "is_channel": true,
            "is_member": true,
            "is_archived": false,
            "is_shared": false,
            "is_ext_shared": false,
            "is_org_shared": false,
            "is_group": false
        }
    })
}

fn synthetic_page(
    messages: Vec<serde_json::Value>,
    next_cursor: Option<&str>,
    is_limited: bool,
) -> serde_json::Value {
    serde_json::json!({
        "ok": true,
        "messages": messages,
        "response_metadata": {"next_cursor": next_cursor.unwrap_or("")},
        "has_more": next_cursor.is_some(),
        "is_limited": is_limited
    })
}

pub(crate) async fn synthetic_http_server(
    responses: Vec<serde_json::Value>,
) -> (String, JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback synthetic Slack HTTP server");
    let address = listener.local_addr().expect("synthetic HTTP address");
    let task = tokio::spawn(async move {
        let mut request_lines = Vec::with_capacity(responses.len());
        for response in responses {
            let (mut stream, _) = listener
                .accept()
                .await
                .expect("accept synthetic Slack request");
            let mut bytes = Vec::new();
            loop {
                let mut chunk = [0_u8; 1024];
                let count = stream
                    .read(&mut chunk)
                    .await
                    .expect("read synthetic Slack request");
                assert!(count > 0, "synthetic Slack request ended before headers");
                bytes.extend_from_slice(&chunk[..count]);
                if bytes.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
                assert!(bytes.len() < 64 * 1024, "synthetic HTTP headers too large");
            }
            request_lines.push(
                String::from_utf8_lossy(&bytes)
                    .split("\r\n")
                    .next()
                    .unwrap_or_default()
                    .to_owned(),
            );
            let body = serde_json::to_vec(&response).expect("serialize synthetic HTTP response");
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream
                .write_all(header.as_bytes())
                .await
                .expect("write synthetic HTTP headers");
            stream
                .write_all(&body)
                .await
                .expect("write synthetic HTTP body");
        }
        request_lines
    });
    (format!("http://{address}/api/"), task)
}

async fn prepared_source(
    team_id: &str,
    responses: Vec<serde_json::Value>,
) -> (SlackWebApiSource, JoinHandle<Vec<String>>) {
    let (base_url, server) = synthetic_http_server(responses).await;
    let mut source = SlackWebApiSource::from_loopback_base_url(
        SlackToken::from_secret("synthetic-orchestration-token").expect("synthetic token"),
        SlackApiConfig::new("synthetic-workspace", team_id, APPROVED_CHANNEL_ID)
            .expect("synthetic Slack API config"),
        &base_url,
    )
    .expect("synthetic loopback Slack source");
    source.probe().await.expect("synthetic Slack preflight");
    (source, server)
}

async fn run_production_history_orchestration(
    source: &mut SlackWebApiSource,
    db: &ImportTestDb,
    retry_unavailable: bool,
    max_history_pages: u32,
) -> Result<(), CliError> {
    let mapping = ImportMapping::single(
        db.workspace_id,
        db.channel_id,
        db.team_id.clone(),
        APPROVED_CHANNEL_ID,
    )
    .expect("synthetic import mapping");
    let mut import_store = PgImportStore {
        store: db.store.clone(),
    };
    run_history_and_replies_import(
        source,
        &db.store,
        &mut import_store,
        &ImportParser::default(),
        &mapping,
        db.workspace_id,
        db.channel_id,
        test_oldest(),
        test_latest(),
        100,
        100,
        max_history_pages,
        100,
        100,
        1,
        retry_unavailable,
    )
    .await
}

#[test]
fn resumed_clean_page_report_is_explicitly_run_scoped() {
    let page = ImportReport {
        source_file_sha256: "c".repeat(64),
        parser_revision: "test".to_owned(),
        provenance: ImportProvenance::new(
            "slack:synthetic-test",
            "2026-09-23T00:00:00Z",
            SourceKind::History,
        )
        .expect("synthetic report provenance"),
        event_ids: Vec::new(),
        held_by_reason: BTreeMap::new(),
        coverage: archive_sources::ImportCoverage {
            complete: true,
            ..archive_sources::ImportCoverage::default()
        },
        held_shapes: Vec::new(),
    };
    let report = archive_sources::ImportRunReport {
        pages_committed: 1,
        page_reports: vec![page],
        last_checkpoint: None,
        cursor_recoveries: 0,
        enumeration_complete: true,
        source_limited: false,
        store_uncertain: 0,
    };

    let output = format_source_report("history", &report);
    assert!(output.contains("this_run_enumeration=complete"));
    assert!(output.contains("this_run_page_coverage=complete"));
    assert!(output.contains("coverage_basis=this_run_only"));
    assert!(
        !output
            .split_whitespace()
            .any(|field| field == "coverage=complete")
    );
}

#[tokio::test]
#[ignore = "requires dedicated synthetic PostgreSQL"]
async fn production_history_orchestration_persists_unavailable_child_and_retries_explicitly() {
    let db = import_test_db().await;
    let root_ts = "1700000600.000001";
    let parent = serde_json::json!({
        "type": "message",
        "team": db.team_id,
        "channel": APPROVED_CHANNEL_ID,
        "user": db.author_id,
        "text": "synthetic history parent",
        "ts": root_ts
    });
    let (mut source, first_server) = prepared_source(
        &db.team_id,
        vec![
            synthetic_auth_response(&db.team_id),
            synthetic_channel_response(&db.team_id),
            synthetic_page(vec![parent.clone()], None, false),
            serde_json::json!({"ok": false, "error": "thread_not_found"}),
        ],
    )
    .await;
    run_production_history_orchestration(&mut source, &db, false, 100)
        .await
        .expect("first production orchestration handles thread_not_found");
    let first_requests = first_server.await.expect("first synthetic HTTP requests");
    assert_eq!(first_requests.len(), 4);
    assert!(first_requests[2].contains("conversations.history"));
    assert!(first_requests[3].contains("conversations.replies"));
    let history_scope = history_scope(&db.team_id, &test_oldest(), &test_latest())
        .expect("synthetic history scope");
    let replies_scope = replies_scope(
        &db.team_id,
        &SlackTs::parse(root_ts).expect("synthetic root timestamp"),
        Some(&test_oldest()),
        Some(&test_latest()),
    )
    .expect("synthetic replies scope");
    let first_status = load_stored_import_status(
        &db.store,
        db.workspace_id,
        db.channel_id,
        &history_scope.scope_key,
        true,
    )
    .await
    .expect("durable first-run aggregate status");
    assert_eq!(first_status.scope_count, 2);
    assert!(first_status.partial);
    assert_eq!(first_status.unavailable_threads, 1);
    assert!(!first_status.enumeration_complete);
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*)
             FROM import_scope_links link
             JOIN import_scopes parent ON parent.id = link.parent_scope_id
             JOIN import_scopes child ON child.id = link.child_scope_id
             WHERE parent.scope_key = $1 AND child.scope_key = $2",
        )
        .bind(&history_scope.scope_key)
        .bind(&replies_scope.scope_key)
        .fetch_one(db.store.pool())
        .await
        .expect("durable selected-root scope link"),
        1
    );

    let (mut source, skipped_server) = prepared_source(
        &db.team_id,
        vec![
            synthetic_auth_response(&db.team_id),
            synthetic_channel_response(&db.team_id),
        ],
    )
    .await;
    run_production_history_orchestration(&mut source, &db, false, 100)
        .await
        .expect("default rerun skips persisted unavailable thread");
    let skipped_requests = skipped_server.await.expect("default rerun HTTP requests");
    assert_eq!(skipped_requests.len(), 2);
    let skipped_status = load_stored_import_status(
        &db.store,
        db.workspace_id,
        db.channel_id,
        &history_scope.scope_key,
        true,
    )
    .await
    .expect("durable status after default skip");
    assert!(skipped_status.partial);
    assert_eq!(skipped_status.unavailable_threads, 1);

    let reply = serde_json::json!({
        "type": "message",
        "team": db.team_id,
        "channel": APPROVED_CHANNEL_ID,
        "user": db.author_id,
        "text": "synthetic retry reply",
        "ts": "1700000600.000002",
        "thread_ts": root_ts
    });
    let (mut source, retry_server) = prepared_source(
        &db.team_id,
        vec![
            synthetic_auth_response(&db.team_id),
            synthetic_channel_response(&db.team_id),
            synthetic_page(vec![parent, reply], None, false),
        ],
    )
    .await;
    run_production_history_orchestration(&mut source, &db, true, 100)
        .await
        .expect("explicit production retry succeeds");
    let retry_requests = retry_server.await.expect("explicit retry HTTP requests");
    assert_eq!(retry_requests.len(), 3);
    assert!(retry_requests[2].contains("conversations.replies"));
    let retried_status = load_stored_import_status(
        &db.store,
        db.workspace_id,
        db.channel_id,
        &history_scope.scope_key,
        true,
    )
    .await
    .expect("durable status after explicit retry");
    assert!(retried_status.enumeration_complete);
    assert!(!retried_status.partial);
    assert_eq!(retried_status.unavailable_threads, 0);
    assert_eq!(
        sqlx::query_scalar::<_, String>(
            "SELECT state FROM ingest_checkpoints
             WHERE workspace_id = $1 AND channel_id = $2 AND checkpoint_key = $3",
        )
        .bind(db.workspace_id)
        .bind(db.channel_id)
        .bind(&replies_scope.scope_key)
        .fetch_one(db.store.pool())
        .await
        .expect("retried replies checkpoint"),
        "complete"
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM import_scope_failures failure
             JOIN import_scopes scope ON scope.id = failure.scope_id
             WHERE scope.scope_key = $1 AND failure.resolved_at IS NOT NULL",
        )
        .bind(&replies_scope.scope_key)
        .fetch_one(db.store.pool())
        .await
        .expect("resolved synthetic thread failure"),
        1
    );
    cleanup_import_test_db(&db).await;
}

#[tokio::test]
#[ignore = "requires dedicated synthetic PostgreSQL"]
async fn production_history_resume_keeps_prior_limited_coverage_out_of_suffix_display() {
    let db = import_test_db().await;
    let (mut source, first_server) = prepared_source(
        &db.team_id,
        vec![
            synthetic_auth_response(&db.team_id),
            synthetic_channel_response(&db.team_id),
            synthetic_page(Vec::new(), Some("resume-cursor"), true),
        ],
    )
    .await;
    let first = run_production_history_orchestration(&mut source, &db, false, 1).await;
    assert!(matches!(
        first,
        Err(CliError::Slack(SourceError::PageLimitExceeded))
    ));
    let first_requests = first_server.await.expect("limited-prefix HTTP requests");
    assert_eq!(first_requests.len(), 3);
    assert!(first_requests[2].contains("conversations.history"));

    let history_scope = history_scope(&db.team_id, &test_oldest(), &test_latest())
        .expect("synthetic resumed history scope");
    let dirty_prefix = load_stored_import_status(
        &db.store,
        db.workspace_id,
        db.channel_id,
        &history_scope.scope_key,
        false,
    )
    .await
    .expect("durable limited-prefix status");
    assert!(!dirty_prefix.enumeration_complete);
    assert!(dirty_prefix.source_limited);
    assert!(dirty_prefix.partial);

    let (mut source, suffix_server) = prepared_source(
        &db.team_id,
        vec![
            synthetic_auth_response(&db.team_id),
            synthetic_channel_response(&db.team_id),
            synthetic_page(Vec::new(), None, false),
        ],
    )
    .await;
    run_production_history_orchestration(&mut source, &db, false, 100)
        .await
        .expect("clean history suffix completes production orchestration");
    let suffix_requests = suffix_server.await.expect("clean-suffix HTTP requests");
    assert_eq!(suffix_requests.len(), 3);
    assert!(suffix_requests[2].contains("conversations.history"));
    assert!(suffix_requests[2].contains("cursor=resume-cursor"));

    let resumed_status = load_stored_import_status(
        &db.store,
        db.workspace_id,
        db.channel_id,
        &history_scope.scope_key,
        true,
    )
    .await
    .expect("durable aggregate status after clean suffix");
    assert!(resumed_status.enumeration_complete);
    assert!(resumed_status.source_limited);
    assert!(resumed_status.partial);
    assert_eq!(
        coverage_status(
            resumed_status.enumeration_complete,
            resumed_status.report_count,
            resumed_status.records_held,
            resumed_status.partial || resumed_status.source_limited || resumed_status.uncertain > 0,
            resumed_status.unavailable_threads,
        ),
        CoverageStatus::Partial
    );
    let durable_scope = sqlx::query(
        "SELECT enumeration_complete, source_limited, coverage_state
         FROM import_scopes WHERE scope_key = $1",
    )
    .bind(&history_scope.scope_key)
    .fetch_one(db.store.pool())
    .await
    .expect("durable history scope after clean suffix");
    assert!(
        durable_scope
            .try_get::<bool, _>("enumeration_complete")
            .unwrap()
    );
    assert!(durable_scope.try_get::<bool, _>("source_limited").unwrap());
    assert_eq!(
        durable_scope
            .try_get::<String, _>("coverage_state")
            .unwrap(),
        "partial"
    );
    cleanup_import_test_db(&db).await;
}

async fn collector_turn(
    source: &mut SlackWebApiSource,
    db: &ImportTestDb,
    import_store: &mut PgImportStore,
    parser: &ImportParser,
    mapping: &ImportMapping,
    window: &archive_sources::PendingWindow,
) -> Result<archive_sources::WindowCompletion, CliError> {
    run_collector_history_and_replies_import(
        source,
        &db.store,
        import_store,
        parser,
        mapping,
        db.workspace_id,
        db.channel_id,
        test_oldest(),
        test_latest(),
        100,
        100,
        100_000,
        100_000,
        1,
        0,
        false,
        window,
    )
    .await
}

/// Two collector turns over one observation window. The first root's replies
/// fail; the failure is recorded, the root is deferred, and the next turn reaches
/// the second root without retrying the first. The window stays incomplete.
#[tokio::test]
#[ignore = "requires dedicated synthetic PostgreSQL"]
async fn collector_turn_defers_failing_root_and_reaches_next_root() {
    let db = import_test_db().await;
    // Both roots and the reply must lie inside the synthetic window
    // (test_oldest..test_latest is one second wide).
    let root_a = "1700000600.000001";
    let root_b = "1700000600.000002";
    let parent = |ts: &str| {
        serde_json::json!({
            "type": "message",
            "team": db.team_id,
            "channel": APPROVED_CHANNEL_ID,
            "user": db.author_id,
            "text": "synthetic collector parent",
            "ts": ts,
            "thread_ts": ts,
            "reply_count": 1
        })
    };
    let reply_b = serde_json::json!({
        "type": "message",
        "user": db.author_id,
        "text": "synthetic collector reply",
        "ts": "1700000600.000003",
        "thread_ts": root_b
    });
    let (mut source, server) = prepared_source(
        &db.team_id,
        vec![
            synthetic_auth_response(&db.team_id),
            synthetic_channel_response(&db.team_id),
            synthetic_page(vec![parent(root_a), parent(root_b)], None, false),
            // The older history is read once per window, not once per turn.
            synthetic_page(vec![], None, false),
            serde_json::json!({"ok": false, "error": "internal_error"}),
            synthetic_page(vec![parent(root_b), reply_b], None, false),
        ],
    )
    .await;
    // Wider than a period, so it reads older history whichever slot the random
    // channel has.
    let window: archive_sources::PendingWindow = serde_json::from_value(serde_json::json!({
        "oldest": "1699827800.000000",
        "latest": test_latest().as_str(),
        "scope_key": "synthetic-collector-window",
        "observation": true,
        "reconciliation": false
    }))
    .expect("synthetic pending window");
    let mapping = ImportMapping::single(
        db.workspace_id,
        db.channel_id,
        db.team_id.clone(),
        APPROVED_CHANNEL_ID,
    )
    .expect("synthetic import mapping");
    let parser = ImportParser::new(archive_sources::PUBLIC_COLLECTOR_PARSER_REVISION)
        .expect("collector parser");
    let mut import_store = PgImportStore {
        store: db.store.clone(),
    };

    let first = collector_turn(
        &mut source,
        &db,
        &mut import_store,
        &parser,
        &mapping,
        &window,
    )
    .await
    .expect("turn one defers the failing root");
    assert!(
        !first.enumeration_complete,
        "a deferred root keeps the window open"
    );
    assert_eq!(first.held_records, 0);
    assert_eq!(
        first.unavailable_threads, 0,
        "no block for a transient root failure"
    );
    let open_a: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM import_scope_failures f
         JOIN import_scopes s ON s.id = f.scope_id
         WHERE s.workspace_id = $1 AND f.root_ts = $2 AND f.resolved_at IS NULL
           AND f.error_code = 'source_failure'",
    )
    .bind(db.workspace_id)
    .bind(root_a)
    .fetch_one(&db.owner)
    .await
    .expect("recorded failure for the first root");
    assert_eq!(open_a, 1);

    let second = collector_turn(
        &mut source,
        &db,
        &mut import_store,
        &parser,
        &mapping,
        &window,
    )
    .await
    .expect("turn two reaches the second root");
    assert!(!second.enumeration_complete, "the first root is still open");
    let requests = tokio::time::timeout(std::time::Duration::from_secs(30), server)
        .await
        .expect("synthetic Slack server finished within 30 seconds")
        .expect("synthetic HTTP requests");
    assert_eq!(
        requests.len(),
        6,
        "probe, history, older history, replies A, replies B"
    );
    assert!(requests[3].contains("conversations.history"));
    assert!(requests[4].contains("conversations.replies") && requests[4].contains(root_a));
    assert!(requests[5].contains("conversations.replies") && requests[5].contains(root_b));
    let completed_b: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM ingest_checkpoints cp
         JOIN import_scopes s ON s.workspace_id = cp.workspace_id
          AND s.channel_id = cp.channel_id AND s.scope_key = cp.checkpoint_key
         WHERE cp.workspace_id = $1 AND s.root_ts_micros = $2 AND cp.state = 'complete'",
    )
    .bind(db.workspace_id)
    .bind(SlackTs::parse(root_b).expect("root b").micros())
    .fetch_one(&db.owner)
    .await
    .expect("second root checkpoint");
    assert_eq!(completed_b, 1, "the second root completes in turn two");
    let still_open_a: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM import_scope_failures f
         JOIN import_scopes s ON s.id = f.scope_id
         WHERE s.workspace_id = $1 AND f.root_ts = $2 AND f.resolved_at IS NULL",
    )
    .bind(db.workspace_id)
    .bind(root_a)
    .fetch_one(&db.owner)
    .await
    .expect("first root failure");
    assert_eq!(still_open_a, 1);
    cleanup_import_test_db(&db).await;
}

// --- Older history and re-read threads --------------------------------------

/// A store as the production collector holds it, with deletion disabled.
async fn production_import_test_db() -> ImportTestDb {
    let mut db = import_test_db().await;
    db.store = db.store.clone().with_deletion_enforced(false);
    db
}

const REVISIT_BASE: i64 = 1_700_000_000;
const PERIOD: i64 = 172_800;

fn at(seconds: i64, micros: u32) -> String {
    format!("{}.{micros:06}", REVISIT_BASE + seconds)
}

fn revisit_window(oldest: i64, latest: i64, key: &str) -> archive_sources::PendingWindow {
    serde_json::from_value(serde_json::json!({
        "oldest": at(oldest, 0),
        "latest": at(latest, 0),
        "scope_key": key,
        "observation": true,
        "reconciliation": false
    }))
    .expect("synthetic observation window")
}

fn record(db: &ImportTestDb, ts: &str, text: &str, extra: serde_json::Value) -> serde_json::Value {
    let mut value = serde_json::json!({
        "type": "message",
        "team": db.team_id,
        "channel": APPROVED_CHANNEL_ID,
        "user": db.author_id,
        "text": text,
        "ts": ts
    });
    if let serde_json::Value::Object(extra) = extra {
        value.as_object_mut().unwrap().extend(extra);
    }
    value
}

fn edited(db: &ImportTestDb, ts: &str) -> serde_json::Value {
    serde_json::json!({"edited": {"user": db.author_id, "ts": ts}})
}

fn parent_of(ts: &str, replies: u64, latest_reply: &str) -> serde_json::Value {
    serde_json::json!({"thread_ts": ts, "reply_count": replies, "latest_reply": latest_reply})
}

fn mock_page(messages: Vec<serde_json::Value>, has_more: bool) -> archive_sources::MockReply {
    let payload = serde_json::to_vec(&serde_json::json!({
        "ok": true, "messages": messages, "has_more": has_more
    }))
    .expect("synthetic page");
    archive_sources::MockReply::page(None, payload, has_more.then(|| "synthetic-more".to_owned()))
}

async fn revisit_turn<S: archive_sources::SlackSource>(
    source: &mut S,
    db: &ImportTestDb,
    window: &archive_sources::PendingWindow,
) -> Result<archive_sources::WindowCompletion, CliError> {
    let mut import_store = PgImportStore {
        store: db.store.clone(),
    };
    revisit_turn_storing(source, &mut import_store, db, window).await
}

async fn revisit_turn_storing<S: archive_sources::SlackSource, St: ImportStore>(
    source: &mut S,
    import_store: &mut St,
    db: &ImportTestDb,
    window: &archive_sources::PendingWindow,
) -> Result<archive_sources::WindowCompletion, CliError> {
    let mapping = ImportMapping::single(
        db.workspace_id,
        db.channel_id,
        db.team_id.clone(),
        APPROVED_CHANNEL_ID,
    )
    .expect("synthetic import mapping");
    let parser = ImportParser::new(archive_sources::PUBLIC_COLLECTOR_PARSER_REVISION)
        .expect("collector parser");
    run_collector_history_and_replies_import(
        source,
        &db.store,
        import_store,
        &parser,
        &mapping,
        db.workspace_id,
        db.channel_id,
        window.oldest().clone(),
        window.latest().clone(),
        100,
        100,
        100_000,
        100_000,
        100,
        0,
        false,
        window,
    )
    .await
}

async fn stored_body(db: &ImportTestDb, ts: &str) -> Option<String> {
    sqlx::query_scalar("SELECT body_text FROM messages WHERE workspace_id = $1 AND source_ts = $2")
        .bind(db.workspace_id)
        .bind(ts)
        .fetch_optional(&db.owner)
        .await
        .expect("synthetic stored body")
}

async fn kept_revisions(db: &ImportTestDb, ts: &str) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT r.body_text FROM message_revisions r JOIN messages m ON m.id = r.message_id
         WHERE m.workspace_id = $1 AND m.source_ts = $2 ORDER BY r.body_text",
    )
    .bind(db.workspace_id)
    .bind(ts)
    .fetch_all(&db.owner)
    .await
    .expect("synthetic revisions")
}

fn history_bounds(request: &archive_sources::SourceRequest) -> (Option<&str>, Option<&str>) {
    match &request.kind {
        archive_sources::SourceRequestKind::History { oldest, latest, .. } => (
            oldest.as_ref().map(SlackTs::as_str),
            latest.as_ref().map(SlackTs::as_str),
        ),
        other => panic!("expected a history request, got {other:?}"),
    }
}

fn replies_request(request: &archive_sources::SourceRequest) -> (&str, Option<&str>, Option<&str>) {
    match &request.kind {
        archive_sources::SourceRequestKind::Replies {
            thread_ts,
            oldest,
            latest,
            ..
        } => (
            thread_ts.as_str(),
            oldest.as_ref().map(SlackTs::as_str),
            latest.as_ref().map(SlackTs::as_str),
        ),
        other => panic!("expected a replies request, got {other:?}"),
    }
}

/// Edits made after a message was first read arrive through the older history
/// (parents) and the re-read of recently replied threads (replies).  Nothing
/// stored is removed, the earlier body stays inside the database, and neither
/// read counts toward the window's coverage.
#[tokio::test]
#[ignore = "requires dedicated synthetic PostgreSQL"]
async fn later_edits_are_stored_without_touching_window_coverage() {
    let db = production_import_test_db().await;
    let (parent, plain, same, deleted) = (at(100, 1), at(200, 2), at(300, 3), at(400, 4));
    let reply = at(500, 5);
    let first = revisit_window(0, PERIOD, "synthetic-revisit-first");
    let mut source = archive_sources::MockSlackSource::new([
        mock_page(
            vec![
                record(&db, &deleted, "synthetic D", serde_json::json!({})),
                record(&db, &same, "synthetic S", serde_json::json!({})),
                record(&db, &plain, "synthetic M", serde_json::json!({})),
                record(
                    &db,
                    &parent,
                    "synthetic parent",
                    parent_of(&parent, 1, &reply),
                ),
            ],
            false,
        ),
        mock_page(vec![], false),
        mock_page(
            vec![
                record(
                    &db,
                    &parent,
                    "synthetic parent",
                    parent_of(&parent, 1, &reply),
                ),
                record(
                    &db,
                    &reply,
                    "synthetic reply",
                    serde_json::json!({"thread_ts": parent}),
                ),
            ],
            false,
        ),
    ]);
    let completion = revisit_turn(&mut source, &db, &first)
        .await
        .expect("first window");
    assert!(completion.enumeration_complete && completion.page_integrity_complete);
    assert_eq!(source.requests().len(), 3);

    let second = revisit_window(PERIOD, 2 * PERIOD, "synthetic-revisit-second");
    let (fresh, authorless, new_reply) = (at(50, 6), at(60, 7), at(270_000, 8));
    let mut source = archive_sources::MockSlackSource::new([
        mock_page(vec![], false),
        mock_page(
            vec![
                record(
                    &db,
                    &same,
                    "synthetic S without a new version",
                    serde_json::json!({}),
                ),
                record(
                    &db,
                    &plain,
                    "synthetic M edited",
                    edited(&db, &at(200_000, 9)),
                ),
                record(
                    &db,
                    &parent,
                    "synthetic parent",
                    parent_of(&parent, 1, &reply),
                ),
                serde_json::json!({"type": "message", "text": "no author", "ts": authorless}),
                record(&db, &fresh, "synthetic N", serde_json::json!({})),
            ],
            false,
        ),
        mock_page(
            vec![
                record(&db, &parent, "synthetic parent edited", {
                    let mut extra = parent_of(&parent, 2, &new_reply);
                    extra["edited"] =
                        serde_json::json!({"user": db.author_id, "ts": at(250_000, 10)});
                    extra
                }),
                record(&db, &reply, "synthetic reply edited", {
                    let mut extra = edited(&db, &at(260_000, 11));
                    extra["thread_ts"] = serde_json::json!(parent);
                    extra
                }),
                record(
                    &db,
                    &new_reply,
                    "synthetic second reply",
                    serde_json::json!({"thread_ts": parent}),
                ),
            ],
            false,
        ),
    ]);
    let completion = revisit_turn(&mut source, &db, &second)
        .await
        .expect("second window");
    assert!(completion.enumeration_complete && completion.page_integrity_complete);
    assert_eq!(
        (completion.held_records, completion.uncertain_events),
        (0, 0)
    );
    assert_eq!(completion.unavailable_threads, 0);
    let requests = source.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(
        history_bounds(&requests[1]).1,
        Some(second.oldest().as_str())
    );
    // The thread is read whole.
    assert_eq!(replies_request(&requests[2]), (parent.as_str(), None, None));

    for (ts, body, earlier) in [
        (&plain, "synthetic M edited", vec!["synthetic M"]),
        (&parent, "synthetic parent edited", vec!["synthetic parent"]),
        (&reply, "synthetic reply edited", vec!["synthetic reply"]),
        // A copy without a newer version is not read into the store.
        (&same, "synthetic S", vec![]),
        // A message that disappeared from Slack stays.
        (&deleted, "synthetic D", vec![]),
        (&fresh, "synthetic N", vec![]),
        (&new_reply, "synthetic second reply", vec![]),
    ] {
        assert_eq!(stored_body(&db, ts).await.as_deref(), Some(body), "{ts}");
        assert_eq!(kept_revisions(&db, ts).await, earlier, "{ts}");
    }
    assert_eq!(stored_body(&db, &authorless).await, None);
    let uncertain: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM messages WHERE workspace_id = $1 AND state <> 'visible'",
    )
    .bind(db.workspace_id)
    .fetch_one(&db.owner)
    .await
    .expect("synthetic states");
    assert_eq!(uncertain, 0);

    // A continued turn of the same window asks Slack for nothing more.
    let mut source = archive_sources::MockSlackSource::new([]);
    revisit_turn(&mut source, &db, &second)
        .await
        .expect("continued second window");
    assert!(source.requests().is_empty());
    cleanup_import_test_db(&db).await;
}

async fn stored_reaction_names(db: &ImportTestDb, ts: &str) -> Option<String> {
    sqlx::query_scalar(
        "SELECT coalesce(string_agg(e ->> 'name', ',' ORDER BY n), '')
         FROM message_reactions r JOIN messages m ON m.id = r.message_id
         LEFT JOIN LATERAL jsonb_array_elements(r.reactions) WITH ORDINALITY AS x(e, n) ON true
         WHERE m.workspace_id = $1 AND m.source_ts = $2 GROUP BY r.message_id",
    )
    .bind(db.workspace_id)
    .bind(ts)
    .fetch_optional(&db.owner)
    .await
    .expect("synthetic reactions")
}

fn reacted(names: &[&str]) -> serde_json::Value {
    let reactions: Vec<_> = names
        .iter()
        .map(|name| serde_json::json!({"name": name, "count": 1, "users": ["U0SYNTHAAA"]}))
        .collect();
    serde_json::json!({ "reactions": reactions })
}

fn with(mut left: serde_json::Value, right: serde_json::Value) -> serde_json::Value {
    left.as_object_mut()
        .unwrap()
        .extend(right.as_object().unwrap().clone());
    left
}

/// A later window stores the reactions of messages whose content did not
/// change, from the older history and from the threads it reads again, even
/// though none of those records reaches the message store.
#[tokio::test]
#[ignore = "requires dedicated synthetic PostgreSQL"]
async fn rereads_store_reactions_of_unchanged_messages() {
    let db = production_import_test_db().await;
    let (parent, plain, reply) = (at(100, 1), at(200, 2), at(500, 5));
    let page = |parent_names: &[&str], reply_names: &[&str]| {
        mock_page(
            vec![
                record(
                    &db,
                    &parent,
                    "synthetic parent",
                    with(parent_of(&parent, 1, &reply), reacted(parent_names)),
                ),
                record(
                    &db,
                    &reply,
                    "synthetic reply",
                    with(
                        serde_json::json!({"thread_ts": parent}),
                        reacted(reply_names),
                    ),
                ),
            ],
            false,
        )
    };
    let first = revisit_window(0, PERIOD, "synthetic-reactions-first");
    let mut source = archive_sources::MockSlackSource::new([
        mock_page(
            vec![
                record(&db, &plain, "synthetic M", serde_json::json!({})),
                record(
                    &db,
                    &parent,
                    "synthetic parent",
                    parent_of(&parent, 1, &reply),
                ),
            ],
            false,
        ),
        mock_page(vec![], false),
        page(&[], &["eyes"]),
    ]);
    revisit_turn(&mut source, &db, &first)
        .await
        .expect("first window");
    assert_eq!(
        stored_reaction_names(&db, &reply).await.as_deref(),
        Some("eyes")
    );

    let second = revisit_window(PERIOD, 2 * PERIOD, "synthetic-reactions-second");
    let mut source = archive_sources::MockSlackSource::new([
        mock_page(vec![], false),
        mock_page(
            vec![
                record(&db, &plain, "synthetic M", reacted(&["tada"])),
                record(
                    &db,
                    &parent,
                    "synthetic parent",
                    with(parent_of(&parent, 1, &reply), reacted(&["+1"])),
                ),
            ],
            false,
        ),
        page(&["+1", "bow"], &["pray"]),
    ]);
    let completion = revisit_turn(&mut source, &db, &second)
        .await
        .expect("second window");
    assert!(completion.enumeration_complete && completion.page_integrity_complete);
    assert_eq!(completion.uncertain_events, 0);
    assert_eq!(source.requests().len(), 3);
    for (ts, names) in [(&plain, "tada"), (&parent, "+1,bow"), (&reply, "pray")] {
        assert_eq!(
            stored_reaction_names(&db, ts).await.as_deref(),
            Some(names),
            "{ts}"
        );
        assert!(kept_revisions(&db, ts).await.is_empty(), "{ts}");
    }
    cleanup_import_test_db(&db).await;
}

/// An older-history read cut off after a page continues from that page's
/// oldest message, without a cursor, and parents from every page are queued.
#[tokio::test]
#[ignore = "requires dedicated synthetic PostgreSQL"]
async fn older_history_resumes_after_the_last_committed_page() {
    let db = production_import_test_db().await;
    let window = revisit_window(10_000_000, 10_000_000 + PERIOD, "synthetic-older-resume");
    let (newer, older) = (at(10_000_000 - 1_000, 1), at(10_000_000 - 2_000, 2));
    let (newer_reply, older_reply) = (at(10_000_000 - 900, 3), at(10_000_000 - 1_900, 4));
    let mut source = archive_sources::MockSlackSource::new([
        mock_page(vec![], false),
        mock_page(
            vec![record(
                &db,
                &newer,
                "synthetic newer parent",
                parent_of(&newer, 1, &newer_reply),
            )],
            true,
        ),
        archive_sources::MockReply::mid_stream_failure(),
    ]);
    assert!(matches!(
        revisit_turn(&mut source, &db, &window).await,
        Err(CliError::Slack(SourceError::MidStreamFailure))
    ));
    assert_eq!(
        history_bounds(&source.requests()[2]).1,
        Some(newer.as_str())
    );

    let thread = |parent: &str, reply: &str| {
        mock_page(
            vec![
                record(&db, parent, "synthetic parent", parent_of(parent, 1, reply)),
                record(
                    &db,
                    reply,
                    "synthetic late reply",
                    serde_json::json!({"thread_ts": parent}),
                ),
            ],
            false,
        )
    };
    let mut source = archive_sources::MockSlackSource::new([
        mock_page(
            vec![record(
                &db,
                &older,
                "synthetic older parent",
                parent_of(&older, 1, &older_reply),
            )],
            false,
        ),
        thread(&older, &older_reply),
        thread(&newer, &newer_reply),
    ]);
    let completion = revisit_turn(&mut source, &db, &window)
        .await
        .expect("resumed window");
    assert!(completion.enumeration_complete);
    let requests = source.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(history_bounds(&requests[0]).1, Some(newer.as_str()));
    assert!(requests.iter().all(|request| request.cursor.is_none()));
    assert_eq!(replies_request(&requests[1]).0, older);
    assert_eq!(replies_request(&requests[2]).0, newer);
    for reply in [&newer_reply, &older_reply] {
        assert_eq!(
            stored_body(&db, reply).await.as_deref(),
            Some("synthetic late reply")
        );
    }
    cleanup_import_test_db(&db).await;
}

/// A thread Slack no longer returns is skipped for this window only, and
/// leaves the window's coverage alone.
#[tokio::test]
#[ignore = "requires dedicated synthetic PostgreSQL"]
async fn a_thread_that_cannot_be_reread_does_not_hold_the_window() {
    let db = production_import_test_db().await;
    let (parent, reply) = (at(100, 1), at(500, 2));
    let first = revisit_window(0, PERIOD, "synthetic-gone-first");
    let mut source = archive_sources::MockSlackSource::new([
        mock_page(
            vec![record(
                &db,
                &parent,
                "synthetic parent",
                parent_of(&parent, 1, &reply),
            )],
            false,
        ),
        mock_page(vec![], false),
        mock_page(
            vec![
                record(
                    &db,
                    &parent,
                    "synthetic parent",
                    parent_of(&parent, 1, &reply),
                ),
                record(
                    &db,
                    &reply,
                    "synthetic reply",
                    serde_json::json!({"thread_ts": parent}),
                ),
            ],
            false,
        ),
    ]);
    revisit_turn(&mut source, &db, &first)
        .await
        .expect("first window");

    let second = revisit_window(PERIOD, 2 * PERIOD, "synthetic-gone-second");
    let (mut source, server) = prepared_source(
        &db.team_id,
        vec![
            synthetic_auth_response(&db.team_id),
            synthetic_channel_response(&db.team_id),
            synthetic_page(vec![], None, false),
            synthetic_page(vec![], None, false),
            serde_json::json!({"ok": false, "error": "thread_not_found"}),
        ],
    )
    .await;
    let completion = revisit_turn(&mut source, &db, &second)
        .await
        .expect("second window");
    assert!(completion.enumeration_complete && completion.page_integrity_complete);
    assert_eq!(completion.unavailable_threads, 0);
    let requests = tokio::time::timeout(std::time::Duration::from_secs(30), server)
        .await
        .expect("synthetic Slack server finished within 30 seconds")
        .expect("synthetic HTTP requests");
    assert!(requests[4].contains("conversations.replies") && requests[4].contains(&parent));
    assert_eq!(
        stored_body(&db, &reply).await.as_deref(),
        Some("synthetic reply")
    );
    let reasons: Vec<String> = sqlx::query_scalar(
        "SELECT f.error_code FROM import_scope_failures f
         JOIN import_scopes s ON s.id = f.scope_id WHERE s.workspace_id = $1",
    )
    .bind(db.workspace_id)
    .fetch_all(&db.owner)
    .await
    .expect("recorded reasons");
    assert_eq!(reasons, ["thread_not_found"]);

    let mut source = archive_sources::MockSlackSource::new([]);
    revisit_turn(&mut source, &db, &second)
        .await
        .expect("continued second window");
    assert!(source.requests().is_empty());
    cleanup_import_test_db(&db).await;
}

/// A stored parent with one stored reply.
async fn seed_thread(db: &ImportTestDb, parent: &str, reply: &str) {
    for (ts, root) in [(parent, None), (reply, Some(parent))] {
        sqlx::query(
            "INSERT INTO messages
                (id, workspace_id, channel_id, source_team_id, source_channel_id, source_ts,
                 source_ts_micros, thread_root_ts, author_slack_user_id, body_text,
                 content_version, source_version_micros, content_hash, created_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, 'synthetic', $6, $7, '\\x00', now())",
        )
        .bind(Uuid::new_v4())
        .bind(db.workspace_id)
        .bind(db.channel_id)
        .bind(&db.team_id)
        .bind(APPROVED_CHANNEL_ID)
        .bind(ts)
        .bind(SlackTs::parse(ts).unwrap().micros())
        .bind(root)
        .bind(&db.author_id)
        .execute(&db.owner)
        .await
        .expect("seed synthetic thread");
    }
}

/// A finished re-read of one thread.
async fn seed_reread(db: &ImportTestDb, scope_key: &str, root: &str) {
    sqlx::query(
        "INSERT INTO import_scopes
            (id, workspace_id, channel_id, scope_key, team_id, source_channel_id, request_kind,
             root_ts, root_ts_micros)
         VALUES ($1, $2, $3, $4, $5, $6, 'revisit_replies', $7, $8)",
    )
    .bind(Uuid::new_v4())
    .bind(db.workspace_id)
    .bind(db.channel_id)
    .bind(scope_key)
    .bind(&db.team_id)
    .bind(APPROVED_CHANNEL_ID)
    .bind(root)
    .bind(SlackTs::parse(root).unwrap().micros())
    .execute(&db.owner)
    .await
    .expect("seed re-read scope");
    sqlx::query(
        "INSERT INTO ingest_checkpoints (workspace_id, channel_id, checkpoint_key, state)
         VALUES ($1, $2, $3, 'complete')",
    )
    .bind(db.workspace_id)
    .bind(db.channel_id)
    .bind(scope_key)
    .execute(&db.owner)
    .await
    .expect("seed re-read checkpoint");
}

async fn recovery_done_count(db: &ImportTestDb) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM import_scopes s
         JOIN ingest_checkpoints cp ON cp.workspace_id = s.workspace_id
          AND cp.channel_id = s.channel_id AND cp.checkpoint_key = s.scope_key
         WHERE s.workspace_id = $1 AND s.request_kind = 'revisit_done' AND cp.state = 'complete'",
    )
    .bind(db.workspace_id)
    .fetch_one(&db.owner)
    .await
    .expect("done scopes")
}

async fn failure_codes(db: &ImportTestDb) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT f.error_code FROM import_scope_failures f
         JOIN import_scopes s ON s.id = f.scope_id WHERE s.workspace_id = $1
         ORDER BY f.failed_at, f.error_code",
    )
    .bind(db.workspace_id)
    .fetch_all(&db.owner)
    .await
    .expect("recorded failure codes")
}

/// The stored attachment links of one message, and its unresolved rows.
/// A thread that has been quiet too long for the usual re-read is read once
/// more while one of its replies has never had its reactions read.
#[tokio::test]
#[ignore = "requires dedicated synthetic PostgreSQL"]
async fn a_quiet_thread_is_read_once_for_the_reactions_of_its_replies() {
    let db = production_import_test_db().await;
    // Thirty days old: inside what Slack shows, past the 14 days of a re-read.
    let base = chrono::Utc::now().timestamp() - 30 * 86_400;
    let (parent, reply) = (format!("{base}.000001"), format!("{}.000002", base + 60));
    seed_thread(&db, &parent, &reply).await;
    let selected = |window_end: i64, key: &'static str| {
        let store = db.store.clone();
        let (workspace_id, channel_id) = (db.workspace_id, db.channel_id);
        async move {
            let as_of = SlackTs::parse(&format!("{window_end}.000000")).unwrap();
            store
                .select_revisit_thread_roots(
                    workspace_id,
                    channel_id,
                    &format!("{key}:history"),
                    &format!("{key}:older"),
                    &as_of,
                    100,
                )
                .await
                .expect("synthetic selection")
        }
    };
    // The channel has finished its recovery re-read.
    sqlx::query(
        "WITH scope AS (
             INSERT INTO import_scopes (id, workspace_id, channel_id, scope_key, team_id,
                 source_channel_id, request_kind)
             VALUES (gen_random_uuid(), $1, $2, 'synthetic-done', $3, $4, 'revisit_done')
             RETURNING scope_key)
         INSERT INTO ingest_checkpoints (workspace_id, channel_id, checkpoint_key, state)
         SELECT $1, $2, scope_key, 'complete' FROM scope",
    )
    .bind(db.workspace_id)
    .bind(db.channel_id)
    .bind(&db.team_id)
    .bind(APPROVED_CHANNEL_ID)
    .execute(&db.owner)
    .await
    .expect("synthetic recovery marker");
    let now = chrono::Utc::now().timestamp();
    let first = selected(now, "synthetic-quiet-1").await;
    assert!(!first.recovery);
    assert_eq!(
        first.roots.iter().map(SlackTs::as_str).collect::<Vec<_>>(),
        [parent.as_str()]
    );

    // A row an export brought in is not a read from Slack.
    sqlx::query(
        "INSERT INTO message_reactions (message_id, reactions, source)
         SELECT id, '[]', 'export' FROM messages WHERE workspace_id = $1 AND source_ts = $2",
    )
    .bind(db.workspace_id)
    .bind(&reply)
    .execute(&db.owner)
    .await
    .expect("synthetic export row");
    assert_eq!(selected(now, "synthetic-quiet-export").await.roots.len(), 1);

    // Once the reply has been read with its reactions, the thread is left.
    sqlx::query("UPDATE message_reactions SET source = 'slack'")
        .execute(&db.owner)
        .await
        .expect("synthetic reaction row");
    assert!(selected(now, "synthetic-quiet-2").await.roots.is_empty());

    // A reply Slack no longer returns never gets a row; a whole read made
    // since the channel began storing reactions ends the search.
    sqlx::query("DELETE FROM message_reactions")
        .execute(&db.owner)
        .await
        .expect("synthetic reset");
    sqlx::query(
        "INSERT INTO message_reactions (message_id, reactions, source, observed_at)
         SELECT id, '[]', 'slack', clock_timestamp() - interval '1 hour'
         FROM messages WHERE workspace_id = $1 AND source_ts = $2",
    )
    .bind(db.workspace_id)
    .bind(&parent)
    .execute(&db.owner)
    .await
    .expect("synthetic first reaction row");
    assert_eq!(selected(now, "synthetic-quiet-3").await.roots.len(), 1);
    seed_reread(&db, "synthetic-quiet-reread", &parent).await;
    assert!(selected(now, "synthetic-quiet-4").await.roots.is_empty());
    cleanup_import_test_db(&db).await;
}

async fn attachment_rows(db: &ImportTestDb, ts: &str) -> (Vec<String>, Vec<String>) {
    let linked = sqlx::query_scalar(
        "SELECT f.slack_file_id FROM message_files mf
         JOIN files f ON f.id = mf.file_id JOIN messages m ON m.id = mf.message_id
         WHERE m.workspace_id = $1 AND m.source_ts = $2 ORDER BY 1",
    )
    .bind(db.workspace_id)
    .bind(ts)
    .fetch_all(&db.owner)
    .await
    .expect("synthetic links");
    let unresolved = sqlx::query_scalar(
        "SELECT u.slack_file_id FROM message_unresolved_files u JOIN messages m ON m.id = u.message_id
         WHERE m.workspace_id = $1 AND m.source_ts = $2 ORDER BY 1",
    )
    .bind(db.workspace_id)
    .bind(ts)
    .fetch_all(&db.owner)
    .await
    .expect("synthetic unresolved rows");
    (linked, unresolved)
}

/// With a 4-hour period, one observation window in each 48 hours reads back
/// 90 days and reads replied threads again.  Every other one reads one page of
/// the newest messages before it, only to find parents with new replies.
#[tokio::test]
#[ignore = "requires dedicated synthetic PostgreSQL"]
async fn only_the_revisit_slot_window_reads_back_and_others_check_the_newest_parents() {
    let db = production_import_test_db().await;
    let windows: Vec<_> = (0..12_i64)
        .map(|k| revisit_window(k * 14_400, (k + 1) * 14_400, &format!("synthetic-slot-{k}")))
        .collect();
    let (reading, plain): (Vec<_>, Vec<_>) = windows
        .iter()
        .partition(|window| window.reads_older(db.channel_id));
    assert_eq!((reading.len(), plain.len()), (1, 11));

    // A parent posted before the window now has a reply the store does not
    // have.  The same page holds a message that is not stored; this read leaves
    // it for the window that reads back.
    let parent = at(-3_600, 1);
    let reply = at(-3_000, 2);
    let unstored = at(-1_800, 3);
    let mut source = archive_sources::MockSlackSource::new([
        mock_page(vec![], false),
        mock_page(
            vec![
                record(&db, &unstored, "synthetic unstored", serde_json::json!({})),
                record(
                    &db,
                    &parent,
                    "synthetic late parent",
                    parent_of(&parent, 1, &reply),
                ),
            ],
            true,
        ),
        mock_page(
            vec![
                record(
                    &db,
                    &parent,
                    "synthetic late parent",
                    parent_of(&parent, 1, &reply),
                ),
                record(
                    &db,
                    &reply,
                    "synthetic late reply",
                    serde_json::json!({"thread_ts": parent}),
                ),
            ],
            false,
        ),
    ]);
    revisit_turn(&mut source, &db, plain[0])
        .await
        .expect("a window outside the slot");
    let requests = source.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(
        history_bounds(&requests[1]).1,
        Some(plain[0].oldest().as_str())
    );
    assert_eq!(requests[1].limit, 200);
    assert!(matches!(
        &requests[2].kind,
        archive_sources::SourceRequestKind::Replies { thread_ts, .. }
            if thread_ts.as_str() == parent
    ));
    let stored: Vec<String> = sqlx::query_scalar(
        "SELECT body_text FROM messages WHERE workspace_id = $1 ORDER BY body_text",
    )
    .bind(db.workspace_id)
    .fetch_all(&db.owner)
    .await
    .expect("synthetic messages");
    assert_eq!(stored, ["synthetic late parent", "synthetic late reply"]);

    // The reading window also reads the replied thread again.
    let mut source = archive_sources::MockSlackSource::new([
        mock_page(vec![], false),
        mock_page(vec![], false),
        mock_page(
            vec![
                record(
                    &db,
                    &parent,
                    "synthetic late parent",
                    parent_of(&parent, 1, &reply),
                ),
                record(
                    &db,
                    &reply,
                    "synthetic late reply",
                    serde_json::json!({"thread_ts": parent}),
                ),
            ],
            false,
        ),
    ]);
    revisit_turn(&mut source, &db, reading[0])
        .await
        .expect("the window in the slot");
    let requests = source.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(
        history_bounds(&requests[1]).1,
        Some(reading[0].oldest().as_str())
    );
    assert_eq!(requests[1].limit, archive_sources::MAX_HISTORY_PAGE_LIMIT);
    cleanup_import_test_db(&db).await;
}

/// A reply whose parent is past the page of newest messages is not stored by
/// the window it was posted in.  The next window that reads back reads the
/// whole thread, so the reply is stored then, although it is older than that
/// window.
#[tokio::test]
#[ignore = "requires dedicated synthetic PostgreSQL"]
async fn a_reply_missed_by_the_newest_page_is_stored_by_the_next_reading_window() {
    let db = production_import_test_db().await;
    let windows: Vec<_> = (0..24_i64)
        .map(|k| {
            revisit_window(
                k * 14_400,
                (k + 1) * 14_400,
                &format!("synthetic-missed-{k}"),
            )
        })
        .collect();
    let plain = (0..12)
        .find(|k| !windows[*k].reads_older(db.channel_id))
        .expect("a window outside the slot");
    let reading = (plain + 1..24)
        .find(|k| windows[*k].reads_older(db.channel_id))
        .expect("a later window in the slot");
    let parent = at(-3_600, 1);
    let reply = at(plain as i64 * 14_400 + 600, 2);
    let newer = at(-1_800, 3);

    // The newest page ends before it reaches the parent.
    let mut source = archive_sources::MockSlackSource::new([
        mock_page(vec![], false),
        mock_page(
            vec![record(
                &db,
                &newer,
                "synthetic newer",
                serde_json::json!({}),
            )],
            true,
        ),
    ]);
    revisit_turn(&mut source, &db, &windows[plain])
        .await
        .expect("a window outside the slot");
    assert_eq!(source.requests().len(), 2);
    assert_eq!(stored_body(&db, &reply).await, None);

    let thread = || {
        vec![
            record(
                &db,
                &parent,
                "synthetic late parent",
                parent_of(&parent, 1, &reply),
            ),
            record(
                &db,
                &reply,
                "synthetic late reply",
                serde_json::json!({"thread_ts": parent}),
            ),
        ]
    };
    let mut source = archive_sources::MockSlackSource::new([
        mock_page(vec![], false),
        mock_page(
            vec![record(
                &db,
                &parent,
                "synthetic late parent",
                parent_of(&parent, 1, &reply),
            )],
            false,
        ),
        mock_page(thread(), false),
    ]);
    revisit_turn(&mut source, &db, &windows[reading])
        .await
        .expect("the next window in the slot");
    let requests = source.requests();
    assert_eq!(requests.len(), 3);
    // The thread is read from its start, up to the end of this window.
    assert!(matches!(
        &requests[2].kind,
        archive_sources::SourceRequestKind::Replies { thread_ts, oldest: None, latest, .. }
            if thread_ts.as_str() == parent && latest.as_ref() == Some(windows[reading].latest())
    ));
    assert!(reply.as_str() < windows[reading].oldest().as_str());
    assert_eq!(
        stored_body(&db, &reply).await.as_deref(),
        Some("synthetic late reply")
    );
    cleanup_import_test_db(&db).await;
}

/// The attachments an edit removed from one message, with the version of the
/// edit that removed each.
async fn detached_rows(db: &ImportTestDb, ts: &str) -> Vec<(String, i64)> {
    sqlx::query_as(
        "SELECT f.slack_file_id, d.detached_version_micros FROM message_detached_files d
         JOIN files f ON f.id = d.file_id JOIN messages m ON m.id = d.message_id
         WHERE m.workspace_id = $1 AND m.source_ts = $2 ORDER BY 1",
    )
    .bind(db.workspace_id)
    .bind(ts)
    .fetch_all(&db.owner)
    .await
    .expect("synthetic detached links")
}

/// An edit re-read after Slack stopped serving a file keeps showing it as
/// stored, without an unresolved row beside it.  A file the edit left out is
/// moved aside, kept in the database, and moves back when a later version
/// lists it again.
#[tokio::test]
#[ignore = "requires dedicated synthetic PostgreSQL"]
async fn an_edit_keeps_every_stored_attachment() {
    let db = production_import_test_db().await;
    let (listed, shortened) = (at(200, 1), at(300, 2));
    let file = |id: &str| serde_json::json!({"id": id, "name": format!("{id}.txt"), "mimetype": "text/plain", "size": 3});
    let flagged = |id: &str, flag: &str| {
        let mut value = file(id);
        value[flag] = serde_json::json!(true);
        value
    };
    let tombstone = |id: &str| serde_json::json!({"id": id, "mode": "tombstone"});
    let with_files = |ts: &str, text: &str, files: Vec<serde_json::Value>| {
        record(&db, ts, text, serde_json::json!({"files": files}))
    };
    let first = revisit_window(0, PERIOD, "synthetic-files-first");
    let stored_files = ["F_SYN_DEL", "F_SYN_FLAG", "F_SYN_HIDE"];
    let shortened_files = ["F_SYN_LEFT", "F_SYN_STAY"];
    let mut source = archive_sources::MockSlackSource::new([
        mock_page(
            vec![
                with_files(&listed, "synthetic listed", stored_files.map(file).to_vec()),
                with_files(
                    &shortened,
                    "synthetic shortened",
                    shortened_files.map(file).to_vec(),
                ),
            ],
            false,
        ),
        mock_page(vec![], false),
    ]);
    revisit_turn(&mut source, &db, &first)
        .await
        .expect("first window");
    assert_eq!(attachment_rows(&db, &listed).await.0, stored_files);
    assert_eq!(attachment_rows(&db, &shortened).await.0, shortened_files);

    // One edited copy lists its files as a tombstone, deleted and hidden by the
    // plan limit, beside a new file and one never served.  The other edited
    // copy leaves a file out.
    let version = at(200_000, 2);
    let edited_with = |ts: &str, text: &str, files: Vec<serde_json::Value>| {
        let mut extra = edited(&db, &version);
        extra["files"] = serde_json::Value::Array(files);
        record(&db, ts, text, extra)
    };
    let edited_listed = |hidden: serde_json::Value| {
        edited_with(
            &listed,
            "synthetic listed edited",
            vec![
                tombstone("F_SYN_DEL"),
                flagged("F_SYN_FLAG", "is_deleted"),
                hidden,
                file("F_SYN_NEW"),
                tombstone("F_SYN_GONE"),
            ],
        )
    };
    let second = revisit_window(PERIOD, 2 * PERIOD, "synthetic-files-second");
    let mut source = archive_sources::MockSlackSource::new([
        mock_page(vec![], false),
        mock_page(
            vec![
                edited_listed(flagged("F_SYN_HIDE", "is_hidden_by_limit")),
                edited_with(
                    &shortened,
                    "synthetic shortened edited",
                    vec![file("F_SYN_STAY")],
                ),
            ],
            false,
        ),
    ]);
    revisit_turn(&mut source, &db, &second)
        .await
        .expect("second window");
    let kept = ["F_SYN_DEL", "F_SYN_FLAG", "F_SYN_HIDE", "F_SYN_NEW"];
    let expected = (
        kept.map(str::to_owned).to_vec(),
        vec!["F_SYN_GONE".to_owned()],
    );
    assert_eq!(attachment_rows(&db, &listed).await, expected);
    assert!(detached_rows(&db, &listed).await.is_empty());
    let stay_only = (vec!["F_SYN_STAY".to_owned()], vec![]);
    let left_aside = vec![(
        "F_SYN_LEFT".to_owned(),
        SlackTs::parse(&version).unwrap().micros(),
    )];
    assert_eq!(attachment_rows(&db, &shortened).await, stay_only);
    assert_eq!(detached_rows(&db, &shortened).await, left_aside);
    assert_eq!(
        stored_body(&db, &listed).await.as_deref(),
        Some("synthetic listed edited")
    );
    assert_eq!(kept_revisions(&db, &listed).await, ["synthetic listed"]);

    // The same versions read again, with one more shown file of each now a
    // tombstone, are not conflicting copies.
    let again = revisit_window(0, PERIOD, "synthetic-files-again");
    let mut source = archive_sources::MockSlackSource::new([
        mock_page(
            vec![
                edited_listed(tombstone("F_SYN_HIDE")),
                edited_with(
                    &shortened,
                    "synthetic shortened edited",
                    vec![tombstone("F_SYN_STAY")],
                ),
            ],
            false,
        ),
        mock_page(vec![], false),
    ]);
    let completion = revisit_turn(&mut source, &db, &again)
        .await
        .expect("same version read again");
    assert_eq!(completion.uncertain_events, 0);
    assert_eq!(attachment_rows(&db, &listed).await, expected);
    assert_eq!(attachment_rows(&db, &shortened).await, stay_only);
    assert_eq!(detached_rows(&db, &shortened).await, left_aside);
    let state: String =
        sqlx::query_scalar("SELECT state FROM messages WHERE workspace_id = $1 AND source_ts = $2")
            .bind(db.workspace_id)
            .bind(&listed)
            .fetch_one(&db.owner)
            .await
            .expect("synthetic state");
    assert_eq!(state, "visible");

    // A later version lists the removed file again, as a tombstone: its link
    // moves back and it is shown as stored.
    let mut extra = edited(&db, &at(400_000, 3));
    extra["files"] = serde_json::json!([file("F_SYN_STAY"), tombstone("F_SYN_LEFT")]);
    let third = revisit_window(2 * PERIOD, 3 * PERIOD, "synthetic-files-third");
    let mut source = archive_sources::MockSlackSource::new([
        mock_page(vec![], false),
        mock_page(
            vec![record(&db, &shortened, "synthetic restored", extra)],
            false,
        ),
    ]);
    revisit_turn(&mut source, &db, &third)
        .await
        .expect("third window");
    assert_eq!(
        attachment_rows(&db, &shortened).await,
        (shortened_files.map(str::to_owned).to_vec(), vec![])
    );
    assert!(detached_rows(&db, &shortened).await.is_empty());
    assert_eq!(
        kept_revisions(&db, &shortened)
            .await
            .last()
            .map(String::as_str),
        Some("synthetic shortened edited")
    );
    cleanup_import_test_db(&db).await;
}

/// Slack replaces an attachment, such as a canvas, without a new message
/// version.  The older-history read, the whole read of a thread with new
/// replies and the thread re-read all take the new size into `files`, and no
/// window conflicts.
#[tokio::test]
#[ignore = "requires dedicated synthetic PostgreSQL"]
async fn a_replaced_attachment_is_taken_by_every_read_and_blocks_no_window() {
    let db = production_import_test_db().await;
    let (parent, plain, reply) = (at(100, 1), at(200, 2), at(500, 3));
    let sized = |ts: &str, id: &str, size: i64, mut extra: serde_json::Value| {
        extra["files"] = serde_json::json!([{"id": id, "name": format!("{id}.canvas"),
            "mimetype": "application/vnd.slack-docs", "size": size}]);
        record(&db, ts, &format!("synthetic {id}"), extra)
    };
    let root = |replies: u64, latest: &str| {
        sized(
            &parent,
            "F_SYN_ROOT",
            10,
            parent_of(&parent, replies, latest),
        )
    };
    let answer = |size: i64| {
        sized(
            &reply,
            "F_SYN_REPLY",
            size,
            serde_json::json!({"thread_ts": parent}),
        )
    };
    let message = |size: i64| sized(&plain, "F_SYN_PLAIN", size, serde_json::json!({}));
    let sizes = async || -> Vec<(String, i64)> {
        sqlx::query_as(
            "SELECT slack_file_id, size_bytes FROM files WHERE workspace_id = $1
             ORDER BY slack_file_id",
        )
        .bind(db.workspace_id)
        .fetch_all(&db.owner)
        .await
        .expect("synthetic sizes")
    };
    let expected = |plain: i64, reply: i64| {
        vec![
            ("F_SYN_PLAIN".to_owned(), plain),
            ("F_SYN_REPLY".to_owned(), reply),
            ("F_SYN_ROOT".to_owned(), 10),
        ]
    };

    let first = revisit_window(0, PERIOD, "synthetic-resized-first");
    let mut source = archive_sources::MockSlackSource::new([
        mock_page(vec![message(10), root(1, &reply)], false),
        mock_page(vec![], false),
        mock_page(vec![root(1, &reply), answer(10)], false),
    ]);
    revisit_turn(&mut source, &db, &first)
        .await
        .expect("first window");
    assert_eq!(sizes().await, expected(10, 10));

    // The older history shows the parent with a second reply, so its whole
    // thread is read for the window.
    let new_reply = at(270_000, 4);
    let second = revisit_window(PERIOD, 2 * PERIOD, "synthetic-resized-second");
    let mut source = archive_sources::MockSlackSource::new([
        mock_page(vec![], false),
        mock_page(vec![message(20), root(2, &new_reply)], false),
        mock_page(
            vec![
                root(2, &new_reply),
                answer(25),
                record(
                    &db,
                    &new_reply,
                    "synthetic second reply",
                    serde_json::json!({"thread_ts": parent}),
                ),
            ],
            false,
        ),
    ]);
    let completion = revisit_turn(&mut source, &db, &second)
        .await
        .expect("second window");
    assert!(completion.enumeration_complete && completion.page_integrity_complete);
    assert!(completion.page_coverage_complete);
    assert_eq!(
        (completion.held_records, completion.uncertain_events),
        (0, 0)
    );
    assert_eq!(source.requests().len(), 3);
    assert_eq!(sizes().await, expected(20, 25));

    // With no new reply, the thread is re-read as a recently replied one.
    let third = revisit_window(2 * PERIOD, 3 * PERIOD, "synthetic-resized-third");
    let mut source = archive_sources::MockSlackSource::new([
        mock_page(vec![], false),
        mock_page(vec![message(20), root(2, &new_reply)], false),
        mock_page(
            vec![
                root(2, &new_reply),
                answer(30),
                record(
                    &db,
                    &new_reply,
                    "synthetic second reply",
                    serde_json::json!({"thread_ts": parent}),
                ),
            ],
            false,
        ),
    ]);
    let completion = revisit_turn(&mut source, &db, &third)
        .await
        .expect("third window");
    assert_eq!(completion.uncertain_events, 0);
    assert_eq!(source.requests().len(), 3);
    assert_eq!(replies_request(&source.requests()[2]).0, parent.as_str());
    assert_eq!(sizes().await, expected(20, 30));
    let conflicts: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM jobs WHERE job_type = 'reconcile_message' AND workspace_id = $1)
              + (SELECT count(*) FROM event_inbox WHERE workspace_id = $1 AND state = 'uncertain')",
    )
    .bind(db.workspace_id)
    .fetch_one(&db.owner)
    .await
    .expect("synthetic conflicts");
    assert_eq!(conflicts, 0);
    cleanup_import_test_db(&db).await;
}

/// A thread with a record the parser held counts as not wholly stored, so a
/// recovery runs again before it counts as done, at most three times.
#[tokio::test]
#[ignore = "requires dedicated synthetic PostgreSQL"]
async fn a_thread_with_an_unstored_record_keeps_recovery_open() {
    let db = production_import_test_db().await;
    let day = 86_400_i64;
    let (parent, reply) = (at(-40 * day, 1), at(-20 * day, 1));
    seed_thread(&db, &parent, &reply).await;
    let authorless = at(-19 * day, 2);
    let new_reply = at(-19 * day, 3);
    for index in 0..3 {
        let start = index * PERIOD;
        let window = revisit_window(start, start + PERIOD, &format!("synthetic-held-{index}"));
        let mut source = archive_sources::MockSlackSource::new([
            mock_page(vec![], false),
            mock_page(vec![], false),
            mock_page(
                vec![
                    record(
                        &db,
                        &reply,
                        "synthetic",
                        serde_json::json!({"thread_ts": parent}),
                    ),
                    serde_json::json!({"type": "message", "text": "no author", "ts": authorless,
                                       "thread_ts": parent}),
                    record(
                        &db,
                        &new_reply,
                        "synthetic new reply",
                        serde_json::json!({"thread_ts": parent}),
                    ),
                ],
                false,
            ),
        ]);
        revisit_turn(&mut source, &db, &window)
            .await
            .expect("observation window");
        assert_eq!(source.requests().len(), 3, "window {index}");
        assert_eq!(
            recovery_done_count(&db).await,
            i64::from(index == 2),
            "window {index}"
        );
    }
    assert_eq!(failure_codes(&db).await, ["parse_failure"; 3]);
    assert_eq!(
        stored_body(&db, &new_reply).await.as_deref(),
        Some("synthetic new reply")
    );
    cleanup_import_test_db(&db).await;
}

/// A store that refuses a re-read page holding one message.
struct RefusingImportStore {
    inner: PgImportStore,
    refused_ts: String,
}

#[async_trait::async_trait]
impl ImportStore for RefusingImportStore {
    async fn commit_page(
        &mut self,
        page: IngestPage,
        metadata: ImportPageMetadata,
        scope: ImportScope,
        source_state: ImportSourcePageState,
        scope_link: Option<ImportScopeLink>,
    ) -> Result<archive_sources::ImportCommitOutcome, StoreError> {
        if scope.request_kind == "revisit_replies"
            && page
                .events
                .iter()
                .any(|event| event.source.ts.as_str() == self.refused_ts)
        {
            return Err(StoreError::Archive(ArchiveError::InvalidInput(
                "synthetic_refusal",
            )));
        }
        self.inner
            .commit_page(page, metadata, scope, source_state, scope_link)
            .await
    }

    async fn mark_cursor_expired(
        &mut self,
        workspace_id: Uuid,
        channel_id: Uuid,
        checkpoint_key: &str,
    ) -> Result<(), StoreError> {
        self.inner
            .mark_cursor_expired(workspace_id, channel_id, checkpoint_key)
            .await
    }
}

/// A thread whose page the store refused is read again in the next window, and
/// recovery counts as done only after that.
#[tokio::test]
#[ignore = "requires dedicated synthetic PostgreSQL"]
async fn a_thread_with_a_refused_page_keeps_recovery_open() {
    let db = production_import_test_db().await;
    let day = 86_400_i64;
    let (parent, reply) = (at(-40 * day, 1), at(-20 * day, 1));
    seed_thread(&db, &parent, &reply).await;
    let new_reply = at(-19 * day, 3);
    let replies = || {
        let thread = serde_json::json!({"thread_ts": parent});
        mock_page(
            vec![
                record(&db, &reply, "synthetic", thread.clone()),
                record(&db, &new_reply, "synthetic new reply", thread),
            ],
            false,
        )
    };
    let mut refusing = RefusingImportStore {
        inner: PgImportStore {
            store: db.store.clone(),
        },
        refused_ts: new_reply.clone(),
    };
    let first = revisit_window(0, PERIOD, "synthetic-refused-first");
    let mut source = archive_sources::MockSlackSource::new([
        mock_page(vec![], false),
        mock_page(vec![], false),
        replies(),
    ]);
    let completion = revisit_turn_storing(&mut source, &mut refusing, &db, &first)
        .await
        .expect("window with a refused page");
    assert!(completion.enumeration_complete && completion.page_integrity_complete);
    assert_eq!(source.requests().len(), 3);
    assert_eq!(failure_codes(&db).await, ["store_rejected"]);
    assert_eq!(stored_body(&db, &new_reply).await, None);
    assert_eq!(recovery_done_count(&db).await, 0);

    let second = revisit_window(PERIOD, 2 * PERIOD, "synthetic-refused-second");
    let mut source = archive_sources::MockSlackSource::new([
        mock_page(vec![], false),
        mock_page(vec![], false),
        replies(),
    ]);
    revisit_turn(&mut source, &db, &second)
        .await
        .expect("window that stores the page");
    assert_eq!(source.requests().len(), 3);
    assert_eq!(
        stored_body(&db, &new_reply).await.as_deref(),
        Some("synthetic new reply")
    );
    assert_eq!(recovery_done_count(&db).await, 1);
    cleanup_import_test_db(&db).await;
}

/// A passing failure ends the turn without giving up on the thread.  The third
/// in a row, or three turns cut off during the request, passes it over.
#[tokio::test]
#[ignore = "requires dedicated synthetic PostgreSQL"]
async fn a_passing_failure_ends_the_turn_before_it_skips_a_thread() {
    let db = production_import_test_db().await;
    let day = 86_400_i64;
    let (first_parent, first_reply) = (at(-40 * day, 1), at(-20 * day, 1));
    let (second_parent, second_reply) = (at(-60 * day, 2), at(-30 * day, 2));
    seed_thread(&db, &first_parent, &first_reply).await;
    seed_thread(&db, &second_parent, &second_reply).await;
    let window = revisit_window(0, PERIOD, "synthetic-passing");
    let unchanged = |parent: &str, reply: &str| {
        synthetic_page(
            vec![record(
                &db,
                reply,
                "synthetic",
                serde_json::json!({"thread_ts": parent}),
            )],
            None,
            false,
        )
    };
    let failure = serde_json::json!({"ok": false, "error": "internal_error"});
    let turn = |replies: Vec<serde_json::Value>, older: bool| {
        let mut responses = vec![
            synthetic_auth_response(&db.team_id),
            synthetic_channel_response(&db.team_id),
        ];
        if older {
            responses.extend([
                synthetic_page(vec![], None, false),
                synthetic_page(vec![], None, false),
            ]);
        }
        responses.extend(replies);
        responses
    };
    for number in 0..2 {
        let (mut source, server) =
            prepared_source(&db.team_id, turn(vec![failure.clone()], number == 0)).await;
        assert!(
            matches!(
                revisit_turn(&mut source, &db, &window).await,
                Err(CliError::Slack(SourceError::ApiError("internal_error")))
            ),
            "turn {number}"
        );
        let requests = server.await.expect("synthetic HTTP requests");
        assert!(
            requests.last().unwrap().contains(&first_parent),
            "turn {number}"
        );
        assert_eq!(
            failure_codes(&db).await,
            vec!["passing_failure"; number + 1]
        );
    }
    // The third failure passes the first thread over and the second is read.
    let (mut source, server) = prepared_source(
        &db.team_id,
        turn(
            vec![failure.clone(), unchanged(&second_parent, &second_reply)],
            false,
        ),
    )
    .await;
    revisit_turn(&mut source, &db, &window)
        .await
        .expect("third turn");
    server.await.expect("synthetic HTTP requests");
    assert_eq!(
        failure_codes(&db).await,
        [
            "passing_failure",
            "passing_failure",
            "passing_failure",
            "source_failure"
        ]
    );
    assert_eq!(recovery_done_count(&db).await, 0);

    // In the next window the first thread's turns are cut off three times: it
    // is passed over without another request.
    let next = revisit_window(PERIOD, 2 * PERIOD, "synthetic-cut-off");
    let root = SlackTs::parse(&first_parent).unwrap();
    for _ in 0..3 {
        let scope = ImportScope::new(
            next.revisit_replies_scope_key(&root),
            db.team_id.clone(),
            APPROVED_CHANNEL_ID.to_owned(),
            "revisit_replies",
            None,
            None,
            Some(root.clone()),
        )
        .unwrap();
        db.store
            .begin_import_thread_attempt(db.workspace_id, db.channel_id, scope)
            .await
            .expect("marker left by a cut-off turn");
    }
    // The second thread was stored wholly before, so only the first is chosen.
    let mut source =
        archive_sources::MockSlackSource::new([mock_page(vec![], false), mock_page(vec![], false)]);
    revisit_turn(&mut source, &db, &next)
        .await
        .expect("window after cut-off turns");
    assert_eq!(source.requests().len(), 2);
    cleanup_import_test_db(&db).await;
}

/// A response that cannot be read ends this window's older history and skips
/// the one thread, so the window still finishes.
#[tokio::test]
#[ignore = "requires dedicated synthetic PostgreSQL"]
async fn unreadable_responses_do_not_hold_the_window() {
    let db = production_import_test_db().await;
    let day = 86_400_i64;
    let (parent, reply) = (at(-40 * day, 1), at(-20 * day, 1));
    seed_thread(&db, &parent, &reply).await;
    let window = revisit_window(0, PERIOD, "synthetic-unreadable");
    let (mut source, server) = prepared_source(
        &db.team_id,
        vec![
            synthetic_auth_response(&db.team_id),
            synthetic_channel_response(&db.team_id),
            synthetic_page(vec![], None, false),
            serde_json::json!({"ok": true}),
            serde_json::json!({"ok": true}),
        ],
    )
    .await;
    let completion = revisit_turn(&mut source, &db, &window)
        .await
        .expect("window with unreadable responses");
    assert!(completion.enumeration_complete && completion.page_integrity_complete);
    server.await.expect("synthetic HTTP requests");
    assert_eq!(failure_codes(&db).await, ["parse_failure"]);
    assert_eq!(recovery_done_count(&db).await, 0);
    let mut source = archive_sources::MockSlackSource::new([]);
    revisit_turn(&mut source, &db, &window)
        .await
        .expect("continued window");
    assert!(source.requests().is_empty());
    cleanup_import_test_db(&db).await;
}

/// A backfill window reads no more older history than before edits were
/// stored, and re-reads no thread.
#[tokio::test]
#[ignore = "requires dedicated synthetic PostgreSQL"]
async fn a_backfill_window_reads_three_older_history_pages() {
    let db = production_import_test_db().await;
    let window: archive_sources::PendingWindow = serde_json::from_value(serde_json::json!({
        "oldest": at(10_000_000, 0),
        "latest": at(10_000_000 + PERIOD, 0),
        "scope_key": "synthetic-backfill-pages",
        "observation": false,
        "reconciliation": false
    }))
    .expect("synthetic backfill window");
    let older = |index: i64| {
        mock_page(
            vec![record(
                &db,
                &at(10_000_000 - 1_000 * index, 1),
                "synthetic older",
                serde_json::json!({}),
            )],
            true,
        )
    };
    let mut source = archive_sources::MockSlackSource::new([
        mock_page(vec![], false),
        older(1),
        older(2),
        older(3),
    ]);
    let completion = revisit_turn(&mut source, &db, &window)
        .await
        .expect("backfill window");
    assert!(completion.enumeration_complete);
    assert_eq!(source.requests().len(), 4);
    cleanup_import_test_db(&db).await;
}

/// A channel's recovery re-read is not done while a thread it skipped for a
/// passing failure may still be read.  A thread that keeps failing is given up
/// on after three tries.
#[tokio::test]
#[ignore = "requires dedicated synthetic PostgreSQL"]
async fn a_recovery_that_skipped_a_thread_runs_again_before_it_counts_as_done() {
    let db = production_import_test_db().await;
    let day = 86_400_i64;
    // Replied to too long ago for the normal selection, within the recovery one.
    // The first thread has the newer reply, so it is read first.
    let (once, once_reply) = (at(-40 * day, 1), at(-20 * day, 1));
    let (always, always_reply) = (at(-60 * day, 2), at(-30 * day, 2));
    seed_thread(&db, &once, &once_reply).await;
    seed_thread(&db, &always, &always_reply).await;
    let late_reply = at(-19 * day, 3);
    // A failure of this one thread, which passes it over at once.
    let failure = || serde_json::json!({"ok": false, "error": "accesslimited"});
    let whole_thread = || {
        let thread = serde_json::json!({"thread_ts": once});
        synthetic_page(
            vec![
                record(&db, &once_reply, "synthetic", thread.clone()),
                record(&db, &late_reply, "synthetic late reply", thread),
            ],
            None,
            false,
        )
    };
    let done = || async {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM import_scopes s
             JOIN ingest_checkpoints cp ON cp.workspace_id = s.workspace_id
              AND cp.channel_id = s.channel_id AND cp.checkpoint_key = s.scope_key
             WHERE s.workspace_id = $1 AND s.request_kind = 'revisit_done'
               AND cp.state = 'complete'",
        )
        .bind(db.workspace_id)
        .fetch_one(&db.owner)
        .await
        .expect("done scopes")
    };
    // The first thread is stored wholly in the second window, so the third
    // does not request it again.
    let replies_per_window = [
        (vec![failure(), failure()], vec![&once, &always]),
        (vec![whole_thread(), failure()], vec![&once, &always]),
        (vec![failure()], vec![&always]),
    ];
    for (index, (replies, roots)) in replies_per_window.into_iter().enumerate() {
        let start = index as i64 * PERIOD;
        let window = revisit_window(start, start + PERIOD, &format!("synthetic-retry-{index}"));
        let mut responses = vec![
            synthetic_auth_response(&db.team_id),
            synthetic_channel_response(&db.team_id),
            synthetic_page(vec![], None, false),
            synthetic_page(vec![], None, false),
        ];
        responses.extend(replies);
        let (mut source, server) = prepared_source(&db.team_id, responses).await;
        let completion = revisit_turn(&mut source, &db, &window)
            .await
            .expect("observation window");
        assert!(completion.enumeration_complete && completion.page_integrity_complete);
        let requests = tokio::time::timeout(std::time::Duration::from_secs(30), server)
            .await
            .expect("synthetic Slack server finished within 30 seconds")
            .expect("synthetic HTTP requests");
        assert_eq!(requests.len(), 4 + roots.len(), "window {index}");
        for (request, root) in requests[4..].iter().zip(roots) {
            assert!(request.contains(root.as_str()), "window {index}");
        }
        assert_eq!(done().await, i64::from(index == 2), "window {index}");
        let stored = stored_body(&db, &late_reply).await;
        assert_eq!(stored.is_some(), index > 0, "window {index}");
    }
    cleanup_import_test_db(&db).await;
}

/// Which stored threads a window reads again.
#[tokio::test]
#[ignore = "requires dedicated synthetic PostgreSQL"]
async fn revisit_selection_takes_recent_and_old_active_threads() {
    let db = production_import_test_db().await;
    let day = 86_400_i64;
    let now = 400 * day;
    let as_of = SlackTs::parse(&at(now, 0)).unwrap();
    // (parent age in days, age of its newest reply in days)
    let threads = [(20, 10), (40, 20), (200, 60), (200, 120), (300, 190)];
    for (index, (parent_age, reply_age)) in threads.iter().enumerate() {
        let index = index as u32 + 1;
        let parent = at(now - parent_age * day, index);
        let reply = at(now - reply_age * day, index);
        seed_thread(&db, &parent, &reply).await;
    }
    let parent_of_thread = |index: usize| at(now - threads[index].0 * day, index as u32 + 1);
    let select = |max| {
        db.store.select_revisit_thread_roots(
            db.workspace_id,
            db.channel_id,
            "synthetic-history",
            "synthetic-older",
            &as_of,
            max,
        )
    };
    let chosen = |roots: &[SlackTs]| -> Vec<String> {
        roots.iter().map(|root| root.as_str().to_owned()).collect()
    };

    // Before any completed re-read: every thread replied to within 180 days,
    // newest reply first.
    let recovery = select(100).await.expect("recovery selection");
    assert!(recovery.recovery && !recovery.truncated);
    assert_eq!(chosen(&recovery.roots), [0, 1, 2, 3].map(parent_of_thread));
    let bounded = select(2).await.expect("bounded selection");
    assert!(bounded.truncated);
    assert_eq!(bounded.roots.len(), 2);

    // A retried recovery leaves out a thread an earlier re-read stored wholly,
    // unless the normal selection takes it, or part of it was not stored.
    for (index, scope) in [
        (0, "synthetic-whole-0"),
        (1, "synthetic-whole-1"),
        (3, "synthetic-whole-3"),
    ] {
        seed_reread(&db, scope, &parent_of_thread(index)).await;
    }
    let retried = select(100).await.expect("retried recovery selection");
    assert!(retried.recovery);
    assert_eq!(chosen(&retried.roots), [0, 2].map(parent_of_thread));
    sqlx::query(
        "INSERT INTO import_scope_failures (id, scope_id, root_ts, error_code)
         SELECT $1, id, root_ts, 'parse_failure' FROM import_scopes WHERE scope_key = 'synthetic-whole-3'",
    )
    .bind(Uuid::new_v4())
    .execute(&db.owner)
    .await
    .expect("seed unstored part");
    let retried = select(100)
        .await
        .expect("recovery selection with an unstored part");
    assert_eq!(chosen(&retried.roots), [0, 2, 3].map(parent_of_thread));

    let done = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO import_scopes
            (id, workspace_id, channel_id, scope_key, team_id, source_channel_id, request_kind)
         VALUES ($1, $2, $3, 'synthetic-done', $4, $5, 'revisit_done')",
    )
    .bind(done)
    .bind(db.workspace_id)
    .bind(db.channel_id)
    .bind(&db.team_id)
    .bind(APPROVED_CHANNEL_ID)
    .execute(&db.owner)
    .await
    .expect("seed done scope");
    sqlx::query(
        "INSERT INTO ingest_checkpoints (workspace_id, channel_id, checkpoint_key, state)
         VALUES ($1, $2, 'synthetic-done', 'complete')",
    )
    .bind(db.workspace_id)
    .bind(db.channel_id)
    .execute(&db.owner)
    .await
    .expect("seed done checkpoint");

    // Afterwards: replied within 14 days, or an old parent still replied to
    // within 90 days.
    let normal = select(100).await.expect("normal selection");
    assert!(!normal.recovery);
    assert_eq!(chosen(&normal.roots), [0, 2].map(parent_of_thread));
    cleanup_import_test_db(&db).await;
}
