//! Isolated PostgreSQL checks for the timeline recent-window query. Every
//! message is synthetic and seeded in the dedicated test database only. Run with
//! `cargo test -- --ignored` after setting the isolated owner/app URLs.

use std::{env, str::FromStr};

use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use chrono::{DateTime, Duration, Utc};
use http_body_util::BodyExt;
use sha2::{Digest, Sha256};
use slacklogger::api::router;
use sqlx::{PgPool, postgres::PgConnectOptions};
use tower::ServiceExt;
use uuid::Uuid;

#[path = "../../../tests/support/db_guard.rs"]
mod db_guard;

#[path = "support/d0_isolation.rs"]
mod d0_isolation;

/// Fixture-only lane gate. Set by the WSL fixture for this test binary alone.
const ISOLATED_GATE: &str = "SLACKLOGGER_D0_ISOLATED_TIMELINE_WINDOW_TEST";

struct Seed {
    token: String,
    workspace_id: Uuid,
    channel_id: Uuid,
}

fn micros(value: DateTime<Utc>) -> DateTime<Utc> {
    DateTime::from_timestamp_micros(value.timestamp_micros()).expect("representable instant")
}

async fn seed(owner: &PgPool, now: DateTime<Utc>) -> Seed {
    let principal_id = Uuid::new_v4();
    let session_id = Uuid::new_v4();
    let workspace_id = Uuid::new_v4();
    let channel_id = Uuid::new_v4();
    let team_id = format!("T_TEST_{}", Uuid::new_v4().simple());
    let slack_user_id = format!("U_TEST_{}", Uuid::new_v4().simple());
    let slack_channel_id = format!("C_TEST_{}", Uuid::new_v4().simple());
    let token = format!("synthetic-window-token-{}", Uuid::new_v4());
    let digest = Sha256::digest(token.as_bytes()).to_vec();
    sqlx::query("INSERT INTO principals (id, display_name, status) VALUES ($1, $2, 'enabled')")
        .bind(principal_id)
        .bind("Synthetic window tester")
        .execute(owner)
        .await
        .expect("insert synthetic principal");
    sqlx::query(
        "INSERT INTO sessions (id, principal_id, token_digest, expires_at) VALUES ($1, $2, $3, $4)",
    )
    .bind(session_id)
    .bind(principal_id)
    .bind(digest)
    .bind(now + Duration::hours(1))
    .execute(owner)
    .await
    .expect("insert synthetic session");
    sqlx::query("INSERT INTO workspaces (id, slack_team_id, display_name, state) VALUES ($1, $2, $3, 'enabled')")
        .bind(workspace_id)
        .bind(&team_id)
        .bind("Synthetic window workspace")
        .execute(owner)
        .await
        .expect("insert synthetic workspace");
    sqlx::query(
        "INSERT INTO slack_users (workspace_id, slack_user_id, display_name) VALUES ($1, $2, $3)",
    )
    .bind(workspace_id)
    .bind(&slack_user_id)
    .bind("Synthetic window user")
    .execute(owner)
    .await
    .expect("insert synthetic Slack user");
    sqlx::query("INSERT INTO channels (id, workspace_id, slack_channel_id, name, kind, collected) VALUES ($1, $2, $3, $4, 'public', true)")
        .bind(channel_id)
        .bind(workspace_id)
        .bind(&slack_channel_id)
        .bind("synthetic-window-channel")
        .execute(owner)
        .await
        .expect("insert synthetic channel");
    sqlx::query("INSERT INTO collection_targets (workspace_id, channel_id, approved_scope, enabled) VALUES ($1, $2, 'messages', true)")
        .bind(workspace_id)
        .bind(channel_id)
        .execute(owner)
        .await
        .expect("insert synthetic collection target");
    sqlx::query("INSERT INTO slack_identity_links (id, principal_id, workspace_id, slack_user_id, verified_at) VALUES ($1, $2, $3, $4, $5)")
        .bind(Uuid::new_v4())
        .bind(principal_id)
        .bind(workspace_id)
        .bind(&slack_user_id)
        .bind(now)
        .execute(owner)
        .await
        .expect("insert synthetic identity link");
    sqlx::query("INSERT INTO memberships (workspace_id, channel_id, slack_user_id, state, checked_at, fresh_until) VALUES ($1, $2, $3, 'active', $4, $5)")
        .bind(workspace_id)
        .bind(channel_id)
        .bind(&slack_user_id)
        .bind(now)
        .bind(now + Duration::hours(1))
        .execute(owner)
        .await
        .expect("insert synthetic membership");
    for (at, text) in [
        (now - Duration::days(120), "synthetic old 120"),
        (now - Duration::days(100), "synthetic old 100"),
        (now - Duration::days(95), "synthetic old 95"),
        (now - Duration::days(80), "synthetic recent 80"),
        (now - Duration::days(40), "synthetic recent 40"),
        (now - Duration::days(5), "synthetic recent 5"),
    ] {
        insert_message(
            owner,
            workspace_id,
            channel_id,
            &team_id,
            &slack_channel_id,
            &slack_user_id,
            at,
            text,
        )
        .await;
    }
    Seed {
        token,
        workspace_id,
        channel_id,
    }
}

#[allow(clippy::too_many_arguments)]
async fn insert_message(
    owner: &PgPool,
    workspace_id: Uuid,
    channel_id: Uuid,
    team_id: &str,
    slack_channel_id: &str,
    slack_user_id: &str,
    at: DateTime<Utc>,
    text: &str,
) -> DateTime<Utc> {
    let at = micros(at);
    let source_ts = format!("{}.{:06}", at.timestamp(), at.timestamp_subsec_micros());
    let source_micros = at.timestamp_micros();
    sqlx::query(
        "INSERT INTO messages
            (id, workspace_id, channel_id, source_team_id, source_channel_id,
             source_ts, source_ts_micros, thread_root_ts, author_slack_user_id,
             body_text, body_format, subtype, state, content_version,
             source_version_micros, content_hash, created_at, observed_at, updated_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, NULL, $8, $9, 'slack_mrkdwn', NULL,
                 'visible', 'v1', $7, $10, $11, $11, $11)",
    )
    .bind(Uuid::new_v4())
    .bind(workspace_id)
    .bind(channel_id)
    .bind(team_id)
    .bind(slack_channel_id)
    .bind(source_ts)
    .bind(source_micros)
    .bind(slack_user_id)
    .bind(text)
    .bind(Sha256::digest(text.as_bytes()).to_vec())
    .bind(at)
    .execute(owner)
    .await
    .expect("insert synthetic message");
    at
}

async fn get(app: &axum::Router, token: &str, uri: &str) -> (StatusCode, serde_json::Value) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(uri)
                .header("authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let value = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, value)
}

fn text_of(body: &serde_json::Value) -> Vec<String> {
    body["items"]
        .as_array()
        .expect("items array")
        .iter()
        .map(|item| item["body"]["text"].as_str().expect("body text").to_owned())
        .collect()
}

/// Admits the owner/app pair. The fixture lane is taken only when its explicit
/// gate is set; every other run keeps the shared db_guard admission unchanged.
fn admit_databases(owner_url: &str, app_url: &str) {
    if env::var(ISOLATED_GATE).is_err() {
        db_guard::assert_dedicated_test_databases(owner_url, app_url);
        return;
    }
    assert_eq!(
        env::var("SLACKLOGGER_MODE").ok().as_deref(),
        Some("d0"),
        "D0 only"
    );
    assert_eq!(
        env::var(ISOLATED_GATE).ok().as_deref(),
        Some("1"),
        "explicit lane approval"
    );
    assert!(
        d0_isolation::require().is_ok(),
        "private namespace/artifact proof required"
    );
    assert!(
        isolated_pair(owner_url, app_url),
        "isolated synthetic target required"
    );
}

fn isolated_pair(owner_url: &str, app_url: &str) -> bool {
    let (Ok(owner), Ok(app)) = (
        PgConnectOptions::from_str(owner_url),
        PgConnectOptions::from_str(app_url),
    ) else {
        return false;
    };
    let target = |options: &PgConnectOptions| {
        options.get_socket().is_none()
            && options.get_host() == "127.0.0.1"
            && options.get_port() == 55435
            && options.get_database() == Some("slacklogger_tde_test")
    };
    target(&owner)
        && target(&app)
        && owner.get_username() == "slacklogger_owner"
        && app.get_username() == "slacklogger_app"
}

fn owner_and_app_urls() -> (String, String) {
    let owner =
        env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL must identify the migration owner");
    let app = env::var("TEST_APP_DATABASE_URL")
        .expect("TEST_APP_DATABASE_URL must identify the non-owner app role");
    admit_databases(&owner, &app);
    (owner, app)
}

/// Runs the whole matrix in one isolated database so the seeded messages and the
/// boundary returned by the server stay consistent across requests.
#[ignore = "requires isolated PostgreSQL"]
#[tokio::test]
async fn isolated_timeline_window_boundary_contract() {
    let (owner_url, app_url) = owner_and_app_urls();
    let owner = PgPool::connect(&owner_url)
        .await
        .expect("owner isolated database must be reachable");
    archive_adapters::PgStore::migrate(&owner)
        .await
        .expect("isolated database migration must succeed");
    let now = Utc::now();
    let seeded = seed(&owner, now).await;
    let app_pool = PgPool::connect(&app_url)
        .await
        .expect("non-owner isolated database must be reachable");
    let store = archive_adapters::PgStore::new(app_pool, vec![5; 32])
        .expect("cursor key must satisfy the store contract");
    let app = router(store);
    let base = format!(
        "/api/v1/workspaces/{}/channels/{}/messages",
        seeded.workspace_id, seeded.channel_id
    );

    // Backward compatibility: no window parameters gives every visible message, newest first, with no cutoff.
    let (status, body) = get(&app, &seeded.token, &format!("{base}?limit=50")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.get("cutoff").is_none(),
        "unfiltered responses carry no cutoff"
    );
    assert_eq!(
        text_of(&body),
        [
            "synthetic recent 5",
            "synthetic recent 40",
            "synthetic recent 80",
            "synthetic old 95",
            "synthetic old 100",
            "synthetic old 120",
        ]
    );

    // Older window: strictly before the server boundary, newest first, paged by cursor.
    let (status, first) = get(
        &app,
        &seeded.token,
        &format!("{base}?window=older_than_90d&limit=2"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let cutoff = first["cutoff"]
        .as_str()
        .expect("window responses carry the boundary")
        .to_owned();
    let boundary = archive_core::parse_utc_micros(&cutoff).expect("canonical boundary");
    let expected = now - Duration::days(90);
    assert!(
        (boundary - expected).num_seconds().abs() < 120,
        "boundary is now minus 90 days"
    );
    assert_eq!(text_of(&first), ["synthetic old 95", "synthetic old 100"]);
    let older_cursor = first["next_cursor"]
        .as_str()
        .expect("a further older page exists")
        .to_owned();
    let (status, second) = get(
        &app,
        &seeded.token,
        &format!("{base}?window=older_than_90d&limit=2&cursor={older_cursor}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        text_of(&second),
        ["synthetic old 120"],
        "the cursor continues without repeats"
    );
    assert!(second["next_cursor"].is_null());
    // A later page recomputes the boundary; the cursor, not the boundary, bounds it.
    assert!(second["cutoff"].is_string());

    // Recent window: at or after the exact boundary, oldest first, continued by its own cursor.
    let (status, recent_first) = get(
        &app,
        &seeded.token,
        &format!("{base}?from={cutoff}&limit=2"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        recent_first.get("cutoff").is_none(),
        "from-window responses carry no cutoff"
    );
    assert_eq!(
        text_of(&recent_first),
        ["synthetic recent 80", "synthetic recent 40"]
    );
    let recent_cursor = recent_first["next_cursor"]
        .as_str()
        .expect("a further recent page exists")
        .to_owned();
    let (status, recent_second) = get(
        &app,
        &seeded.token,
        &format!("{base}?from={cutoff}&limit=2&cursor={recent_cursor}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(text_of(&recent_second), ["synthetic recent 5"]);
    assert!(recent_second["next_cursor"].is_null());

    // Inclusive lower bound: a message whose timestamp equals `from` is returned.
    let forty = micros(now - Duration::days(40));
    let exact = archive_core::format_utc_micros(forty);
    let (status, inclusive) = get(
        &app,
        &seeded.token,
        &format!("{base}?from={exact}&limit=50"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        text_of(&inclusive),
        ["synthetic recent 40", "synthetic recent 5"]
    );

    // Cursor integrity: a cursor from one window is rejected by another window.
    let (status, mixed) = get(
        &app,
        &seeded.token,
        &format!("{base}?from={cutoff}&limit=2&cursor={older_cursor}"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(mixed["error"]["code"], "invalid_cursor");
    let (status, unfiltered_cursor) = get(&app, &seeded.token, &format!("{base}?limit=1")).await;
    assert_eq!(status, StatusCode::OK);
    let all_cursor = unfiltered_cursor["next_cursor"]
        .as_str()
        .expect("unfiltered cursor")
        .to_owned();
    let (status, mixed_all) = get(
        &app,
        &seeded.token,
        &format!("{base}?window=older_than_90d&limit=2&cursor={all_cursor}"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(mixed_all["error"]["code"], "invalid_cursor");

    // Strict parameters: a malformed boundary, both parameters, or an unknown window is rejected.
    for uri in [
        format!("{base}?from=2026-07-15T12:00:00Z"),
        format!("{base}?from=2026-07-15T12:00:00.000001%2B09:00"),
        format!("{base}?window=older_than_91d"),
        format!("{base}?window=older_than_90d&from={exact}"),
    ] {
        let (status, body) = get(&app, &seeded.token, &uri).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
        assert_eq!(body["error"]["code"], "invalid_query", "{uri}");
    }
}
