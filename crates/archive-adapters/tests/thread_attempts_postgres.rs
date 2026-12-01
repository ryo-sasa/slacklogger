//! Replies attempt markers, root deferral, and unknown-subtype storage against a
//! disposable loopback database. The test runs only when `TEST_DATABASE_URL`
//! (owner) and `TEST_APP_DATABASE_URL` (app role) point to a loopback database
//! whose name contains `test`. Without them it is skipped, and the skip is printed.
use archive_adapters::{PgStore, THREAD_FAILURE_SOURCE, ThreadAttemptOutcome};
use archive_core::{
    ImportScope, ImportScopeLink, ImportSourcePageState, IngestPage, SlackTs, SourceKind,
};
use archive_sources::{
    ImportMapping, ImportParser, ImportProvenance, PUBLIC_COLLECTOR_PARSER_REVISION,
};
use serde_json::json;
use sqlx::{
    PgPool, Row,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use std::str::FromStr;
use uuid::Uuid;

const CURSOR_KEY: [u8; 32] = [83; 32];
const OLDEST: &str = "1700000000.000000";
const LATEST: &str = "1700003600.000000";
const ROOT_A: &str = "1700000100.000001";
const ROOT_B: &str = "1700000200.000002";
const REPLY_A: &str = "1700000150.000001";

fn urls() -> Option<(String, String)> {
    let owner = std::env::var("TEST_DATABASE_URL").ok()?;
    let app = std::env::var("TEST_APP_DATABASE_URL").ok()?;
    for url in [&owner, &app] {
        let options = PgConnectOptions::from_str(url).expect("test database URL");
        assert!(
            options.get_socket().is_none() && options.get_host() == "127.0.0.1",
            "test database must be reached over loopback TCP only"
        );
        assert!(
            options
                .get_database()
                .is_some_and(|name| name.starts_with("slacklogger_") && name.contains("test")),
            "test database must be a disposable slacklogger test database"
        );
    }
    Some((owner, app))
}

fn ts(value: &str) -> SlackTs {
    SlackTs::parse(value).expect("synthetic timestamp")
}

fn mapping(workspace_id: Uuid, channel_id: Uuid, team: &str, channel: &str) -> ImportMapping {
    ImportMapping::single(workspace_id, channel_id, team, channel).expect("mapping")
}

fn history_scope(team: &str, channel: &str, key: &str) -> ImportScope {
    ImportScope::new(
        key,
        team,
        channel,
        "history",
        Some(ts(OLDEST)),
        Some(ts(LATEST)),
        None,
    )
    .expect("history scope")
}

fn replies_scope(team: &str, channel: &str, root: &str) -> ImportScope {
    ImportScope::new(
        format!("replies-{root}"),
        team,
        channel,
        "replies",
        Some(ts(OLDEST)),
        Some(ts(LATEST)),
        Some(ts(root)),
    )
    .expect("replies scope")
}

fn parse(
    rows: serde_json::Value,
    mapping: &ImportMapping,
    kind: SourceKind,
) -> archive_sources::ImportBatch {
    ImportParser::new(PUBLIC_COLLECTOR_PARSER_REVISION)
        .expect("parser revision")
        .parse(
            &serde_json::to_vec(&rows).expect("json"),
            mapping,
            kind,
            ImportProvenance::new("slack:synthetic", "2026-10-22T00:00:00Z", kind)
                .expect("provenance"),
        )
        .expect("parse")
}

#[tokio::test]
async fn thread_attempts_defer_roots_and_unknown_subtypes_are_stored() {
    let Some((owner_url, app_url)) = urls() else {
        eprintln!(
            "SKIPPED thread_attempts_postgres: TEST_DATABASE_URL/TEST_APP_DATABASE_URL not set"
        );
        return;
    };
    let owner = PgPoolOptions::new()
        .max_connections(4)
        .connect(&owner_url)
        .await
        .expect("owner connection");
    PgStore::migrate(&owner).await.expect("migration");
    let app: PgPool = PgPoolOptions::new()
        .max_connections(4)
        .connect(&app_url)
        .await
        .expect("app connection");
    let store = PgStore::new(app, CURSOR_KEY.to_vec()).expect("store");

    // A fresh workspace/channel per run keeps the test independent of old rows.
    let workspace_id = Uuid::new_v4();
    let channel_id = Uuid::new_v4();
    let tag = &workspace_id.simple().to_string()[..12];
    let team = format!("T_SYN_{tag}");
    let channel = format!("C_SYN_{tag}");
    sqlx::query(
        "INSERT INTO workspaces (id, slack_team_id, display_name, state, policy_generation)
         VALUES ($1, $2, 'Synthetic Thread Workspace', 'enabled', 0)",
    )
    .bind(workspace_id)
    .bind(&team)
    .execute(&owner)
    .await
    .expect("seed workspace");
    sqlx::query(
        "INSERT INTO channels (id, workspace_id, slack_channel_id, name, kind, collected)
         VALUES ($1, $2, $3, 'synthetic-thread', 'public', true)",
    )
    .bind(channel_id)
    .bind(workspace_id)
    .bind(&channel)
    .execute(&owner)
    .await
    .expect("seed channel");
    sqlx::query(
        "INSERT INTO collection_targets (workspace_id, channel_id, approved_scope, enabled)
         VALUES ($1, $2, 'messages', true)",
    )
    .bind(workspace_id)
    .bind(channel_id)
    .execute(&owner)
    .await
    .expect("seed target");

    let map = mapping(workspace_id, channel_id, &team, &channel);
    let hist_key = format!("history-{tag}");
    let hist = history_scope(&team, &channel, &hist_key);

    // History page: two roots. The second is an off-allowlist subtype, which the
    // public collector revision stores as a message instead of holding it.
    let batch = parse(
        json!([
            {"type":"message","user":"U_SYN_1","text":"root a","ts":ROOT_A},
            {"type":"message","subtype":"future_subtype","user":"U_SYN_2",
             "text":"root b","ts":ROOT_B}
        ]),
        &map,
        SourceKind::History,
    );
    assert!(batch.held.is_empty(), "unknown subtype must not be held");
    let metadata = batch.metadata(&map).expect("metadata");
    store
        .ingest_import_page_scoped(
            IngestPage {
                workspace_id,
                channel_id,
                checkpoint_key: hist_key.clone(),
                next_cursor: None,
                events: batch.events,
            },
            metadata,
            hist.clone(),
            ImportSourcePageState {
                enumeration_complete: true,
                source_limited: false,
                source_cursor: None,
                thread_parents: None,
                reactions: Vec::new(),
            },
            None,
        )
        .await
        .expect("history page");

    let stored =
        sqlx::query("SELECT subtype FROM messages WHERE workspace_id = $1 AND source_ts = $2")
            .bind(workspace_id)
            .bind(ROOT_B)
            .fetch_one(&owner)
            .await
            .expect("stored unknown-subtype message");
    assert_eq!(
        stored.get::<Option<String>, _>("subtype").as_deref(),
        Some("future_subtype")
    );
    let held: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM import_held_records h
         JOIN import_page_reports r ON r.id = h.report_id
         WHERE r.workspace_id = $1",
    )
    .bind(workspace_id)
    .fetch_one(&owner)
    .await
    .expect("held count");
    assert_eq!(held, 0);

    // Each root gets a child replies scope linked to the history scope.
    let root_a_scope = replies_scope(&team, &channel, ROOT_A);
    let root_b_scope = replies_scope(&team, &channel, ROOT_B);
    let link = ImportScopeLink::new(hist_key.clone()).expect("link");
    for scope in [&root_a_scope, &root_b_scope] {
        store
            .ensure_import_scope_link(workspace_id, channel_id, scope.clone(), link.clone())
            .await
            .expect("scope link");
    }

    let roots = |limit: u32| {
        let store = &store;
        let hist = &hist;
        async move {
            store
                .select_import_thread_roots(workspace_id, channel_id, hist.clone(), limit, false)
                .await
                .expect("select roots")
                .roots
                .iter()
                .map(|root| root.as_str().to_owned())
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(roots(1).await, vec![ROOT_A.to_owned()]);

    // A turn cut by its timeout leaves the open marker: root A is deferred.
    let _cut_turn = store
        .begin_import_thread_attempt(workspace_id, channel_id, root_a_scope.clone())
        .await
        .expect("begin attempt A");
    assert_eq!(
        roots(1).await,
        vec![ROOT_B.to_owned()],
        "A must be deferred"
    );

    // A source failure for B defers it too; the window cannot complete.
    let attempt_b = store
        .begin_import_thread_attempt(workspace_id, channel_id, root_b_scope.clone())
        .await
        .expect("begin attempt B");
    store
        .finish_import_thread_attempt(
            workspace_id,
            channel_id,
            root_b_scope.clone(),
            attempt_b,
            ThreadAttemptOutcome::Failed(THREAD_FAILURE_SOURCE),
        )
        .await
        .expect("record failure B");
    assert!(roots(1).await.is_empty(), "both roots deferred");
    let status = store
        .load_import_scope_status(workspace_id, channel_id, &hist_key, true)
        .await
        .expect("status");
    assert!(
        !status.enumeration_complete,
        "a deferred root keeps the window incomplete"
    );
    let failed_code: String = sqlx::query_scalar(
        "SELECT f.error_code FROM import_scope_failures f
         JOIN import_scopes s ON s.id = f.scope_id
         WHERE s.workspace_id = $1 AND s.scope_key = $2
           AND f.resolved_at IS NULL AND f.error_code <> 'attempt_open'",
    )
    .bind(workspace_id)
    .bind(root_b_scope.scope_key.as_str())
    .fetch_one(&owner)
    .await
    .expect("recorded failure");
    assert_eq!(failed_code, THREAD_FAILURE_SOURCE);

    // After the backoff, both roots are eligible again, in root order.
    sqlx::query(
        "UPDATE import_scope_failures SET failed_at = now() - interval '2 hours'
         WHERE scope_id IN (SELECT id FROM import_scopes WHERE workspace_id = $1)",
    )
    .bind(workspace_id)
    .execute(&owner)
    .await
    .expect("age failures");
    assert_eq!(
        roots(2).await,
        vec![ROOT_A.to_owned(), ROOT_B.to_owned()],
        "backoff expired"
    );

    // Root A succeeds: its page commits, the open rows resolve, and the marker
    // is removed by the settled outcome.
    let attempt_a = store
        .begin_import_thread_attempt(workspace_id, channel_id, root_a_scope.clone())
        .await
        .expect("begin attempt A again");
    let reply = parse(
        json!([
            {"type":"message","user":"U_SYN_1","text":"root a","ts":ROOT_A,"thread_ts":ROOT_A},
            {"type":"message","user":"U_SYN_3","text":"reply a","ts":REPLY_A,"thread_ts":ROOT_A}
        ]),
        &map,
        SourceKind::History,
    );
    let reply_metadata = reply.metadata(&map).expect("reply metadata");
    store
        .ingest_import_page_scoped(
            IngestPage {
                workspace_id,
                channel_id,
                checkpoint_key: root_a_scope.scope_key.clone(),
                next_cursor: None,
                events: reply.events,
            },
            reply_metadata,
            root_a_scope.clone(),
            ImportSourcePageState {
                enumeration_complete: true,
                source_limited: false,
                source_cursor: None,
                thread_parents: None,
                reactions: Vec::new(),
            },
            Some(link.clone()),
        )
        .await
        .expect("replies page A");
    store
        .finish_import_thread_attempt(
            workspace_id,
            channel_id,
            root_a_scope.clone(),
            attempt_a,
            ThreadAttemptOutcome::Settled,
        )
        .await
        .expect("settle A");
    let open_a: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM import_scope_failures f
         JOIN import_scopes s ON s.id = f.scope_id
         WHERE s.workspace_id = $1 AND s.scope_key = $2 AND f.resolved_at IS NULL",
    )
    .bind(workspace_id)
    .bind(root_a_scope.scope_key.as_str())
    .fetch_one(&owner)
    .await
    .expect("open rows A");
    assert_eq!(open_a, 0, "success leaves no open marker or failure");
    assert_eq!(roots(2).await, vec![ROOT_B.to_owned()], "A is complete");

    // Only the known failure codes can be recorded.
    let invalid = store
        .finish_import_thread_attempt(
            workspace_id,
            channel_id,
            root_b_scope.clone(),
            Uuid::new_v4(),
            ThreadAttemptOutcome::Failed("thread_not_found"),
        )
        .await;
    assert!(invalid.is_err(), "unknown failure code must be rejected");
}
