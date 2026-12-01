use std::{env, sync::Arc};

use async_trait::async_trait;
use axum::{
    body::Body,
    http::{Request, StatusCode, Version},
};
use chrono::{Duration, Utc};
use http_body_util::BodyExt;
use sha2::{Digest, Sha256};
use slacklogger::{
    ContentProviderError, EncryptedObjectProvider,
    api::{router, router_with_content_provider},
};
use sqlx::PgPool;
use tokio::sync::Notify;
use tower::ServiceExt;
use uuid::Uuid;

#[path = "../../../tests/support/db_guard.rs"]
mod db_guard;

#[derive(Clone)]
struct BlockingContentProvider {
    started: Arc<Notify>,
    release: Arc<Notify>,
    bytes: Arc<Vec<u8>>,
}

#[async_trait]
impl EncryptedObjectProvider for BlockingContentProvider {
    async fn read_verified(
        &self,
        _workspace_id: Uuid,
        _record: &archive_adapters::FileDeliveryRecord,
    ) -> Result<Vec<u8>, ContentProviderError> {
        self.started.notify_one();
        self.release.notified().await;
        Ok((*self.bytes).clone())
    }
}

fn test_router() -> axum::Router {
    // `connect_lazy` keeps these boundary tests independent of a running
    // database: requests without a bearer token must be rejected before the
    // store is touched.  Database-backed tests use the isolated URL below.
    let pool = PgPool::connect_lazy(
        "postgres://slacklogger_test:slacklogger_test@127.0.0.1:55432/slacklogger_test",
    )
    .expect("lazy test pool should accept a valid URL");
    let store =
        archive_adapters::PgStore::new(pool, vec![7; 32]).expect("a 32-byte cursor key is valid");
    router(store)
}

async fn body_json(response: axum::response::Response) -> serde_json::Value {
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("response body should be readable")
        .to_bytes();
    serde_json::from_slice(&bytes).expect("API error should be JSON")
}

#[tokio::test]
async fn protected_routes_require_bearer_and_ignore_user_headers() {
    let app = test_router();
    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/me")
                .header("x-user-id", "00000000-0000-4000-8000-000000000001")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        response
            .headers()
            .get("connection")
            .and_then(|value| value.to_str().ok()),
        Some("close")
    );
    let request_id = response
        .headers()
        .get("x-request-id")
        .expect("error responses carry a correlation ID")
        .to_str()
        .unwrap()
        .to_owned();
    let body = body_json(response).await;
    assert_eq!(body["error"]["code"], "authentication_required");
    assert_eq!(body["error"]["request_id"], request_id);
}

#[tokio::test]
async fn malformed_auth_is_a_safe_json_error_without_token_echo() {
    let app = test_router();
    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/workspaces/not-a-uuid/status")
                .header("authorization", "Basic secret-value")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body = body_json(response).await;
    let serialized = serde_json::to_string(&body).unwrap();
    assert!(!serialized.contains("secret-value"));
    assert!(!serialized.contains("not-a-uuid"));
    assert!(body["error"]["request_id"].as_str().is_some());
}

#[tokio::test]
async fn duplicate_authorization_headers_are_rejected() {
    let response = test_router()
        .oneshot(
            Request::builder()
                .uri("/api/v1/me")
                .header("authorization", "Bearer first-token")
                .header("authorization", "Bearer second-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body = body_json(response).await;
    assert_eq!(body["error"]["code"], "authentication_required");
}

#[tokio::test]
async fn liveness_is_management_only_and_contains_no_database_details() {
    let app = test_router();
    let response = app
        .oneshot(
            Request::builder()
                .uri("/internal/health/live")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.headers().get("x-request-id").is_some());
    let body = body_json(response).await;
    assert_eq!(body, serde_json::json!({"status": "ok"}));
}

#[tokio::test]
async fn unstructured_router_errors_are_normalized_with_the_same_request_id() {
    let cases = [
        (
            "GET",
            "/unknown",
            Body::empty(),
            StatusCode::NOT_FOUND,
            "resource_not_found",
        ),
        (
            "POST",
            "/internal/health/live",
            Body::empty(),
            StatusCode::METHOD_NOT_ALLOWED,
            "method_not_allowed",
        ),
        (
            "POST",
            "/api/v1/workspaces/00000000-0000-4000-8000-000000000001/search",
            Body::from(vec![b'x'; 1_048_577]),
            StatusCode::PAYLOAD_TOO_LARGE,
            "request_too_large",
        ),
    ];

    for (method, uri, body, expected_status, expected_code) in cases {
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json");
        if expected_status == StatusCode::PAYLOAD_TOO_LARGE {
            request = request.header("content-length", "1048577");
        }
        let response = test_router()
            .oneshot(request.body(body).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), expected_status, "{method} {uri}");
        assert_eq!(
            response
                .headers()
                .get("connection")
                .and_then(|value| value.to_str().ok()),
            Some("close"),
            "HTTP/1 error responses close the connection when the body may remain unread: {method} {uri}"
        );
        let request_id = response
            .headers()
            .get("x-request-id")
            .expect("normalized error carries a correlation ID")
            .to_str()
            .unwrap()
            .to_owned();
        let body = body_json(response).await;
        assert_eq!(body["error"]["code"], expected_code);
        assert_eq!(body["error"]["request_id"], request_id);
    }
}

#[tokio::test]
async fn http2_errors_do_not_emit_hop_by_hop_connection_header() {
    let response = test_router()
        .oneshot(
            Request::builder()
                .version(Version::HTTP_2)
                .uri("/api/v1/me")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert!(response.headers().get("connection").is_none());
    let body = body_json(response).await;
    assert_eq!(body["error"]["code"], "authentication_required");
}

/// Check readiness through the non-owner application pool.  This is run with
/// `cargo test -- --ignored` in the isolated PostgreSQL environment.
#[ignore = "requires isolated PostgreSQL"]
#[tokio::test]
async fn isolated_database_health_contract() {
    let owner_url =
        env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL must identify the migration owner");
    let app_url = env::var("TEST_APP_DATABASE_URL")
        .expect("TEST_APP_DATABASE_URL must identify the non-owner app role");
    db_guard::assert_dedicated_test_databases(&owner_url, &app_url);
    let owner = PgPool::connect(&owner_url)
        .await
        .expect("owner isolated database must be reachable");
    archive_adapters::PgStore::migrate(&owner)
        .await
        .expect("isolated database migration must succeed");
    let pool = PgPool::connect(&app_url)
        .await
        .expect("non-owner isolated test database must be reachable");
    let store = archive_adapters::PgStore::new(pool, vec![9; 32])
        .expect("cursor key must satisfy the store contract");
    let app = router(store);
    let response = app
        .oneshot(
            Request::builder()
                .uri("/internal/health/ready")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

/// Seed only random synthetic identities in the caller-provided disposable
/// database, then exercise the authenticated read paths. CI/WSL runs this
/// with `cargo test -- --ignored`. Migrations and synthetic
/// fixtures use the owner URL; all HTTP calls use the non-owner app URL.
#[ignore = "requires isolated PostgreSQL"]
#[tokio::test]
async fn isolated_database_authz_and_contract() {
    let owner_url =
        env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL must identify the migration owner");
    let app_url = env::var("TEST_APP_DATABASE_URL")
        .expect("TEST_APP_DATABASE_URL must identify the non-owner app role");
    db_guard::assert_dedicated_test_databases(&owner_url, &app_url);
    let owner_pool = PgPool::connect(&owner_url)
        .await
        .expect("owner isolated test database must be reachable");
    archive_adapters::PgStore::migrate(&owner_pool)
        .await
        .expect("isolated test database migration must succeed");

    let principal_id = Uuid::new_v4();
    let workspace_id = Uuid::new_v4();
    let channel_id = Uuid::new_v4();
    let session_id = Uuid::new_v4();
    let slack_user_id = format!("U_TEST_{}", Uuid::new_v4().simple());
    let slack_channel_id = format!("C_TEST_{}", Uuid::new_v4().simple());
    let token = format!("synthetic-token-{}", Uuid::new_v4());
    let token_digest = Sha256::digest(token.as_bytes()).to_vec();
    let principal_b_id = Uuid::new_v4();
    let workspace_b_id = Uuid::new_v4();
    let channel_b_id = Uuid::new_v4();
    let session_b_id = Uuid::new_v4();
    let slack_user_b_id = format!("U_TEST_{}", Uuid::new_v4().simple());
    let slack_channel_b_id = format!("C_TEST_{}", Uuid::new_v4().simple());
    let token_b = format!("synthetic-token-{}", Uuid::new_v4());
    let token_b_digest = Sha256::digest(token_b.as_bytes()).to_vec();
    let now = Utc::now();

    sqlx::query("INSERT INTO principals (id, display_name, status) VALUES ($1, $2, 'enabled')")
        .bind(principal_id)
        .bind("Synthetic API tester")
        .execute(&owner_pool)
        .await
        .expect("insert synthetic principal");
    sqlx::query(
        "INSERT INTO sessions (id, principal_id, token_digest, expires_at) VALUES ($1, $2, $3, $4)",
    )
    .bind(session_id)
    .bind(principal_id)
    .bind(token_digest)
    .bind(now + Duration::hours(1))
    .execute(&owner_pool)
    .await
    .expect("insert synthetic session");
    sqlx::query("INSERT INTO workspaces (id, slack_team_id, display_name, state) VALUES ($1, $2, $3, 'enabled')")
        .bind(workspace_id)
        .bind(format!("T_TEST_{}", Uuid::new_v4().simple()))
        .bind("Synthetic workspace")
        .execute(&owner_pool)
        .await
        .expect("insert synthetic workspace");
    sqlx::query(
        "INSERT INTO slack_users (workspace_id, slack_user_id, display_name) VALUES ($1, $2, $3)",
    )
    .bind(workspace_id)
    .bind(&slack_user_id)
    .bind("Synthetic user")
    .execute(&owner_pool)
    .await
    .expect("insert synthetic Slack user");
    sqlx::query("INSERT INTO channels (id, workspace_id, slack_channel_id, name, kind, collected) VALUES ($1, $2, $3, $4, 'public', true)")
        .bind(channel_id)
        .bind(workspace_id)
        .bind(&slack_channel_id)
        .bind("synthetic-api-channel")
        .execute(&owner_pool)
        .await
        .expect("insert synthetic channel");
    sqlx::query("INSERT INTO collection_targets (workspace_id, channel_id, approved_scope, enabled) VALUES ($1, $2, 'messages', true)")
        .bind(workspace_id)
        .bind(channel_id)
        .execute(&owner_pool)
        .await
        .expect("insert synthetic collection target");
    sqlx::query("INSERT INTO slack_identity_links (id, principal_id, workspace_id, slack_user_id, verified_at) VALUES ($1, $2, $3, $4, $5)")
        .bind(Uuid::new_v4())
        .bind(principal_id)
        .bind(workspace_id)
        .bind(&slack_user_id)
        .bind(now)
        .execute(&owner_pool)
        .await
        .expect("insert synthetic identity link");
    sqlx::query("INSERT INTO memberships (workspace_id, channel_id, slack_user_id, state, checked_at, fresh_until) VALUES ($1, $2, $3, 'active', $4, $5)")
        .bind(workspace_id)
        .bind(channel_id)
        .bind(&slack_user_id)
        .bind(now)
        .bind(now + Duration::hours(1))
        .execute(&owner_pool)
        .await
        .expect("insert synthetic membership");

    // A second principal/workspace pair proves that `/me` derives its
    // workspace list from the authenticated session rather than from a
    // caller-supplied header or a global workspace query.
    sqlx::query("INSERT INTO principals (id, display_name, status) VALUES ($1, $2, 'enabled')")
        .bind(principal_b_id)
        .bind("Synthetic API tester B")
        .execute(&owner_pool)
        .await
        .expect("insert second synthetic principal");
    sqlx::query(
        "INSERT INTO sessions (id, principal_id, token_digest, expires_at) VALUES ($1, $2, $3, $4)",
    )
    .bind(session_b_id)
    .bind(principal_b_id)
    .bind(token_b_digest)
    .bind(now + Duration::hours(1))
    .execute(&owner_pool)
    .await
    .expect("insert second synthetic session");
    sqlx::query("INSERT INTO workspaces (id, slack_team_id, display_name, state) VALUES ($1, $2, $3, 'enabled')")
        .bind(workspace_b_id)
        .bind(format!("T_TEST_{}", Uuid::new_v4().simple()))
        .bind("Synthetic workspace B")
        .execute(&owner_pool)
        .await
        .expect("insert second synthetic workspace");
    sqlx::query(
        "INSERT INTO slack_users (workspace_id, slack_user_id, display_name) VALUES ($1, $2, $3)",
    )
    .bind(workspace_b_id)
    .bind(&slack_user_b_id)
    .bind("Synthetic user B")
    .execute(&owner_pool)
    .await
    .expect("insert second synthetic Slack user");
    sqlx::query("INSERT INTO channels (id, workspace_id, slack_channel_id, name, kind, collected) VALUES ($1, $2, $3, $4, 'public', true)")
        .bind(channel_b_id)
        .bind(workspace_b_id)
        .bind(&slack_channel_b_id)
        .bind("synthetic-api-channel-b")
        .execute(&owner_pool)
        .await
        .expect("insert second synthetic channel");
    sqlx::query("INSERT INTO collection_targets (workspace_id, channel_id, approved_scope, enabled) VALUES ($1, $2, 'messages', true)")
        .bind(workspace_b_id)
        .bind(channel_b_id)
        .execute(&owner_pool)
        .await
        .expect("insert second synthetic collection target");
    sqlx::query("INSERT INTO slack_identity_links (id, principal_id, workspace_id, slack_user_id, verified_at) VALUES ($1, $2, $3, $4, $5)")
        .bind(Uuid::new_v4())
        .bind(principal_b_id)
        .bind(workspace_b_id)
        .bind(&slack_user_b_id)
        .bind(now)
        .execute(&owner_pool)
        .await
        .expect("insert second synthetic identity link");
    sqlx::query("INSERT INTO memberships (workspace_id, channel_id, slack_user_id, state, checked_at, fresh_until) VALUES ($1, $2, $3, 'active', $4, $5)")
        .bind(workspace_b_id)
        .bind(channel_b_id)
        .bind(&slack_user_b_id)
        .bind(now)
        .bind(now + Duration::hours(1))
        .execute(&owner_pool)
        .await
        .expect("insert second synthetic membership");

    let app_pool = PgPool::connect(&app_url)
        .await
        .expect("non-owner isolated test database must be reachable");
    let store = archive_adapters::PgStore::new(app_pool, vec![11; 32])
        .expect("cursor key must satisfy the store contract");
    let app = router(store);

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/me")
                .header("authorization", format!("Bearer {token}"))
                // This must not change the authenticated principal.
                .header("x-user-id", Uuid::new_v4().to_string())
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let me = body_json(response).await;
    assert_eq!(me["id"], principal_id.to_string());
    assert_eq!(me["display_name"], "Synthetic API tester");
    let workspaces = me["workspaces"]
        .as_array()
        .expect("/me includes an array of visible workspaces");
    assert_eq!(workspaces.len(), 1);
    assert_eq!(workspaces[0]["id"], workspace_id.to_string());
    assert_eq!(workspaces[0]["display_name"], "Synthetic workspace");

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/me")
                .header("authorization", format!("Bearer {token_b}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let me_b = body_json(response).await;
    assert_eq!(me_b["id"], principal_b_id.to_string());
    let workspaces_b = me_b["workspaces"]
        .as_array()
        .expect("second principal /me includes workspaces");
    assert_eq!(workspaces_b.len(), 1);
    assert_eq!(workspaces_b[0]["id"], workspace_b_id.to_string());
    assert_ne!(workspaces_b[0]["id"], workspace_id.to_string());

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/v1/workspaces/{workspace_id}/channels"))
                .header("authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let channels = body_json(response).await;
    assert_eq!(channels["items"][0]["id"], channel_id.to_string());

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/v1/workspaces/{workspace_id}/search"))
                .method("POST")
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"query":"anything","mode":"semantic"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let semantic = body_json(response).await;
    assert_eq!(semantic["error"]["code"], "semantic_unavailable");

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/v1/workspaces/{workspace_id}/search"))
                .method("POST")
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(Body::from("{"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let malformed_json = body_json(response).await;
    assert_eq!(malformed_json["error"]["code"], "invalid_query");
    assert!(malformed_json["error"]["request_id"].as_str().is_some());

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/workspaces/not-a-uuid/status")
                .header("authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let malformed = body_json(response).await;
    assert_eq!(malformed["error"]["code"], "invalid_query");
    assert!(malformed["error"]["request_id"].as_str().is_some());

    // Revoking the only active membership removes the workspace from the
    // same authenticated principal's list without granting it to anyone
    // else or requiring a session replacement.
    sqlx::query(
        "UPDATE memberships
         SET state = 'inactive'
         WHERE workspace_id = $1 AND channel_id = $2 AND slack_user_id = $3",
    )
    .bind(workspace_id)
    .bind(channel_id)
    .bind(&slack_user_id)
    .execute(&owner_pool)
    .await
    .expect("revoke synthetic membership");
    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/me")
                .header("authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let me_after_revoke = body_json(response).await;
    assert_eq!(me_after_revoke["id"], principal_id.to_string());
    assert_eq!(
        me_after_revoke["workspaces"]
            .as_array()
            .expect("revoked /me workspace list is an array")
            .len(),
        0
    );
}

/// Shared disposable fixture for blocked content-provider authorization races.
///
/// Every caller supplies the isolated owner URL after the database guard has
/// run. All identifiers are fresh so the ignored tests can run concurrently
/// against the same dedicated database without sharing rows.
struct FileDeliveryFixture {
    owner: PgPool,
    workspace_id: Uuid,
    channel_id: Uuid,
    message_id: Uuid,
    file_id: Uuid,
    session_id: Uuid,
    token: String,
    bytes: Vec<u8>,
}

#[derive(Clone, Copy)]
enum FileDeliveryMutation {
    RevokeSession,
    InactivateMembership,
    DeleteMessage,
}

#[derive(Clone)]
struct StaticContentProvider {
    bytes: Arc<Vec<u8>>,
}

#[async_trait]
impl EncryptedObjectProvider for StaticContentProvider {
    async fn read_verified(
        &self,
        _workspace_id: Uuid,
        _record: &archive_adapters::FileDeliveryRecord,
    ) -> Result<Vec<u8>, ContentProviderError> {
        Ok((*self.bytes).clone())
    }
}

fn isolated_database_urls() -> (String, String) {
    let owner_url =
        env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL must identify the migration owner");
    let app_url = env::var("TEST_APP_DATABASE_URL")
        .expect("TEST_APP_DATABASE_URL must identify the non-owner app role");
    db_guard::assert_dedicated_test_databases(&owner_url, &app_url);
    (owner_url, app_url)
}

async fn seed_file_delivery_fixture(owner_url: &str) -> FileDeliveryFixture {
    let owner = PgPool::connect(owner_url)
        .await
        .expect("owner isolated database must be reachable");
    archive_adapters::PgStore::migrate(&owner)
        .await
        .expect("isolated database migration must succeed");

    let principal_id = Uuid::new_v4();
    let workspace_id = Uuid::new_v4();
    let channel_id = Uuid::new_v4();
    let message_id = Uuid::new_v4();
    let file_id = Uuid::new_v4();
    let object_id = Uuid::new_v4();
    let session_id = Uuid::new_v4();
    let slack_user_id = format!("U_FILE_{}", Uuid::new_v4().simple());
    let slack_channel_id = format!("C_FILE_{}", Uuid::new_v4().simple());
    let team_id = format!("T_FILE_{}", Uuid::new_v4().simple());
    let token = format!("synthetic-file-token-{}", Uuid::new_v4());
    let token_digest = Sha256::digest(token.as_bytes()).to_vec();
    let bytes = b"synthetic attachment body".to_vec();
    let checksum = Sha256::digest(&bytes).to_vec();
    let now = Utc::now();

    sqlx::query("INSERT INTO principals (id, display_name, status) VALUES ($1, $2, 'enabled')")
        .bind(principal_id)
        .bind("Synthetic file tester")
        .execute(&owner)
        .await
        .expect("insert synthetic principal");
    sqlx::query(
        "INSERT INTO sessions (id, principal_id, token_digest, expires_at)
         VALUES ($1, $2, $3, $4)",
    )
    .bind(session_id)
    .bind(principal_id)
    .bind(token_digest)
    .bind(now + Duration::hours(1))
    .execute(&owner)
    .await
    .expect("insert synthetic session");
    sqlx::query(
        "INSERT INTO workspaces (id, slack_team_id, display_name, state)
         VALUES ($1, $2, $3, 'enabled')",
    )
    .bind(workspace_id)
    .bind(&team_id)
    .bind("Synthetic file workspace")
    .execute(&owner)
    .await
    .expect("insert synthetic workspace");
    sqlx::query(
        "INSERT INTO slack_users (workspace_id, slack_user_id, display_name, deleted)
         VALUES ($1, $2, $3, false)",
    )
    .bind(workspace_id)
    .bind(&slack_user_id)
    .bind("Synthetic file user")
    .execute(&owner)
    .await
    .expect("insert synthetic Slack user");
    sqlx::query(
        "INSERT INTO channels
            (id, workspace_id, slack_channel_id, name, kind, collected)
         VALUES ($1, $2, $3, $4, 'public', true)",
    )
    .bind(channel_id)
    .bind(workspace_id)
    .bind(&slack_channel_id)
    .bind("synthetic-file-channel")
    .execute(&owner)
    .await
    .expect("insert synthetic channel");
    sqlx::query(
        "INSERT INTO collection_targets
            (workspace_id, channel_id, approved_scope, enabled)
         VALUES ($1, $2, 'messages', true)",
    )
    .bind(workspace_id)
    .bind(channel_id)
    .execute(&owner)
    .await
    .expect("insert synthetic collection target");
    sqlx::query(
        "INSERT INTO slack_identity_links
            (id, principal_id, workspace_id, slack_user_id, verified_at)
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(Uuid::new_v4())
    .bind(principal_id)
    .bind(workspace_id)
    .bind(&slack_user_id)
    .bind(now)
    .execute(&owner)
    .await
    .expect("insert synthetic identity link");
    sqlx::query(
        "INSERT INTO memberships
            (workspace_id, channel_id, slack_user_id, state, checked_at, fresh_until)
         VALUES ($1, $2, $3, 'active', $4, $5)",
    )
    .bind(workspace_id)
    .bind(channel_id)
    .bind(&slack_user_id)
    .bind(now)
    .bind(now + Duration::hours(1))
    .execute(&owner)
    .await
    .expect("insert synthetic membership");
    sqlx::query(
        "INSERT INTO messages
            (id, workspace_id, channel_id, source_team_id, source_channel_id,
             source_ts, source_ts_micros, thread_root_ts, author_slack_user_id,
             body_text, body_format, subtype, state, content_version,
             source_version_micros, content_hash, created_at, observed_at, updated_at)
         VALUES ($1, $2, $3, $4, $5, '1701000100.000001', 1701000100000001,
                 NULL, $6, $7, 'slack_mrkdwn', NULL, 'visible', 'v1',
                 1701000100000001, $8, $9, $9, $9)",
    )
    .bind(message_id)
    .bind(workspace_id)
    .bind(channel_id)
    .bind(&team_id)
    .bind(&slack_channel_id)
    .bind(&slack_user_id)
    .bind("synthetic file message")
    .bind(Sha256::digest(b"synthetic file message").to_vec())
    .bind(now)
    .execute(&owner)
    .await
    .expect("insert synthetic message");
    sqlx::query(
        "INSERT INTO files
            (id, workspace_id, slack_file_id, name, mime_type, size_bytes,
             object_ref, checksum, crypto_format, key_version, state)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 'age-v1',
                 'd0-age-x25519-v1', 'ready')",
    )
    .bind(file_id)
    .bind(workspace_id)
    .bind(format!("F_FILE_{}", Uuid::new_v4().simple()))
    .bind("synthetic.txt")
    .bind("text/plain")
    .bind(bytes.len() as i64)
    .bind(object_id.to_string())
    .bind(checksum)
    .execute(&owner)
    .await
    .expect("insert synthetic file");
    // A ready file is delivered only with its released ledger row.
    sqlx::query(
        "INSERT INTO file_objects
            (workspace_id, object_ref, slack_file_id, origin, hold_reason, content_bytes,
             content_sha256, content_kind, object_bytes, object_sha256, crypto_format,
             key_version)
         SELECT workspace_id, object_ref, slack_file_id, 'fetched', 'not_ready', size_bytes,
                checksum, 'text', size_bytes + 200, decode(repeat('00', 32), 'hex'),
                crypto_format, key_version
         FROM files WHERE id = $1",
    )
    .bind(file_id)
    .execute(&owner)
    .await
    .expect("insert synthetic ledger row");
    sqlx::query(
        "UPDATE file_objects SET hold_reason = NULL WHERE workspace_id = $1 AND object_ref = $2",
    )
    .bind(workspace_id)
    .bind(object_id.to_string())
    .execute(&owner)
    .await
    .expect("release synthetic ledger row");
    sqlx::query("INSERT INTO message_files (message_id, file_id) VALUES ($1, $2)")
        .bind(message_id)
        .bind(file_id)
        .execute(&owner)
        .await
        .expect("link synthetic file");

    FileDeliveryFixture {
        owner,
        workspace_id,
        channel_id,
        message_id,
        file_id,
        session_id,
        token,
        bytes,
    }
}

async fn app_with_file_provider(
    app_url: &str,
    provider: Option<Arc<dyn EncryptedObjectProvider>>,
) -> axum::Router {
    let app_pool = PgPool::connect(app_url)
        .await
        .expect("non-owner isolated test database must be reachable");
    let store = archive_adapters::PgStore::new(app_pool, vec![13; 32])
        .expect("cursor key must satisfy the store contract");
    router_with_content_provider(store, provider)
}

fn file_delivery_request(fixture: &FileDeliveryFixture) -> Request<Body> {
    Request::builder()
        .uri(format!(
            "/api/v1/workspaces/{}/files/{}/content",
            fixture.workspace_id, fixture.file_id
        ))
        .header("authorization", format!("Bearer {}", fixture.token))
        .body(Body::empty())
        .unwrap()
}

async fn blocked_delivery_response(
    fixture: &FileDeliveryFixture,
    app_url: &str,
    mutation: FileDeliveryMutation,
) -> axum::response::Response {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let provider = BlockingContentProvider {
        started: started.clone(),
        release: release.clone(),
        bytes: Arc::new(fixture.bytes.clone()),
    };
    let app = app_with_file_provider(app_url, Some(Arc::new(provider))).await;
    let response_task = tokio::spawn(app.oneshot(file_delivery_request(fixture)));
    tokio::time::timeout(std::time::Duration::from_secs(10), started.notified())
        .await
        .expect("content provider should be reached");

    match mutation {
        FileDeliveryMutation::RevokeSession => {
            sqlx::query("UPDATE sessions SET revoked_at = clock_timestamp() WHERE id = $1")
                .bind(fixture.session_id)
                .execute(&fixture.owner)
                .await
                .expect("revoke synthetic session");
        }
        FileDeliveryMutation::InactivateMembership => {
            sqlx::query(
                "UPDATE memberships SET state = 'inactive'
                 WHERE workspace_id = $1 AND channel_id = $2",
            )
            .bind(fixture.workspace_id)
            .bind(fixture.channel_id)
            .execute(&fixture.owner)
            .await
            .expect("inactivate synthetic membership");
        }
        FileDeliveryMutation::DeleteMessage => {
            sqlx::query("UPDATE messages SET state = 'deleted' WHERE id = $1")
                .bind(fixture.message_id)
                .execute(&fixture.owner)
                .await
                .expect("delete synthetic message");
        }
    }
    release.notify_one();

    tokio::time::timeout(std::time::Duration::from_secs(10), response_task)
        .await
        .expect("blocked delivery request should complete")
        .expect("request task should complete")
        .expect("router response should complete")
}

async fn assert_file_error(
    response: axum::response::Response,
    expected_status: StatusCode,
    expected_code: &str,
    forbidden_body: &[u8],
    token: &str,
) {
    assert!(!forbidden_body.is_empty());
    assert!(!token.is_empty());
    assert_eq!(response.status(), expected_status);
    assert_eq!(
        response
            .headers()
            .get("connection")
            .and_then(|value| value.to_str().ok()),
        Some("close")
    );
    assert!(
        response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("application/json"))
    );
    let request_id = response
        .headers()
        .get("x-request-id")
        .expect("file error has a correlation ID")
        .to_str()
        .expect("correlation ID is ASCII")
        .to_owned();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("file error body should be readable")
        .to_bytes();
    assert!(
        !bytes
            .windows(forbidden_body.len())
            .any(|window| window == forbidden_body)
    );
    assert!(
        !bytes
            .windows(token.len())
            .any(|window| window == token.as_bytes())
    );
    let body: serde_json::Value =
        serde_json::from_slice(&bytes).expect("file error should be safe JSON");
    assert_eq!(body["error"]["code"], expected_code);
    assert!(body["error"]["message"].is_string());
    assert_eq!(body["error"]["request_id"], request_id);
}

/// The byte provider may block on local filesystem/age work. Revoking the
/// exact session while it is blocked must prevent the later response even if
/// the principal/membership/file row remains visible.
#[ignore = "requires isolated PostgreSQL"]
#[tokio::test]
async fn isolated_file_delivery_rechecks_revoked_session_before_response() {
    let (owner_url, app_url) = isolated_database_urls();
    let fixture = seed_file_delivery_fixture(&owner_url).await;
    let response =
        blocked_delivery_response(&fixture, &app_url, FileDeliveryMutation::RevokeSession).await;
    assert_file_error(
        response,
        StatusCode::UNAUTHORIZED,
        "authentication_required",
        &fixture.bytes,
        &fixture.token,
    )
    .await;
}

/// Membership changes during a blocked read must hide the file before any
/// provider bytes are returned.
#[ignore = "requires isolated PostgreSQL"]
#[tokio::test]
async fn isolated_file_delivery_rechecks_membership_before_response() {
    let (owner_url, app_url) = isolated_database_urls();
    let fixture = seed_file_delivery_fixture(&owner_url).await;
    let response = blocked_delivery_response(
        &fixture,
        &app_url,
        FileDeliveryMutation::InactivateMembership,
    )
    .await;
    assert_file_error(
        response,
        StatusCode::NOT_FOUND,
        "resource_not_found",
        &fixture.bytes,
        &fixture.token,
    )
    .await;
}

/// Message deletion during a blocked read must fence the locator and prevent
/// a late provider result from becoming a visible response.
#[ignore = "requires isolated PostgreSQL"]
#[tokio::test]
async fn isolated_file_delivery_rechecks_message_visibility_before_response() {
    let (owner_url, app_url) = isolated_database_urls();
    let fixture = seed_file_delivery_fixture(&owner_url).await;
    let response =
        blocked_delivery_response(&fixture, &app_url, FileDeliveryMutation::DeleteMessage).await;
    assert_file_error(
        response,
        StatusCode::NOT_FOUND,
        "resource_not_found",
        &fixture.bytes,
        &fixture.token,
    )
    .await;
}

/// A missing provider and a provider that returns bytes not matching the
/// trusted database locator both fail with the same safe JSON availability
/// response. The file row is still authorized before either failure is shown.
#[ignore = "requires isolated PostgreSQL"]
#[tokio::test]
async fn isolated_file_delivery_provider_failures_are_safe_unavailable_errors() {
    let (owner_url, app_url) = isolated_database_urls();
    let fixture = seed_file_delivery_fixture(&owner_url).await;

    let app = app_with_file_provider(&app_url, None).await;
    let response = app
        .oneshot(file_delivery_request(&fixture))
        .await
        .expect("router response should complete");
    assert_file_error(
        response,
        StatusCode::SERVICE_UNAVAILABLE,
        "archive_unavailable",
        &fixture.bytes,
        &fixture.token,
    )
    .await;

    let invalid_bytes = Arc::new(b"tampered provider bytes".to_vec());
    let provider = StaticContentProvider {
        bytes: invalid_bytes.clone(),
    };
    let app = app_with_file_provider(&app_url, Some(Arc::new(provider))).await;
    let response = app
        .oneshot(file_delivery_request(&fixture))
        .await
        .expect("router response should complete");
    assert_file_error(
        response,
        StatusCode::SERVICE_UNAVAILABLE,
        "archive_unavailable",
        invalid_bytes.as_slice(),
        &fixture.token,
    )
    .await;
}
