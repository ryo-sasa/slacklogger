//! The browser attachment route against the dedicated synthetic database. The
//! Web connects as `slacklogger_trial_web` with its read and session grants
//! plus the two attachment grant files. Needs `psql` in PATH.

#![cfg(unix)]

use std::{
    fs,
    io::{Read, Seek, SeekFrom, Write},
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use archive_adapters::{PgBrowserSessions, PgStore};
use archive_auth::{
    AuthError, VerifiedSlackIdentity,
    session::{
        BrowserSessionPrincipal, BrowserSessionStore, IssuedBrowserSession, new_session_secret,
        session_digest,
    },
    web::SESSION_COOKIE,
};
use archive_objects::{ObjectLimits, ObjectRoot, RecipientPair, SealedObject, X25519Identity};
use async_trait::async_trait;
use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
    response::Response,
};
use http_body_util::BodyExt;
use sha2::{Digest, Sha256};
use slacklogger::{
    api::browser_router_with_features,
    attachment_delivery::{AttachmentDelivery, DeliveryLimits},
    attachment_key::KeySource,
};
use sqlx::{PgPool, Row, postgres::PgPoolOptions};
use tokio::io::AsyncReadExt;
use tower::ServiceExt;
use uuid::Uuid;

#[path = "../../../tests/support/db_guard.rs"]
mod db_guard;

const ORIGIN: &str = "https://archive.example.test";
const SECRET: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const WEB: &str = "slacklogger_trial_web";
const CHUNK: usize = archive_objects::STREAM_CHUNK_BYTES;

struct Directory(PathBuf);

impl Directory {
    fn new() -> Self {
        let path = std::env::temp_dir()
            .canonicalize()
            .expect("temporary directory")
            .join(format!("slacklogger-web-attachments-{}", Uuid::new_v4()));
        private_directory(&path);
        Self(path)
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn private_directory(path: &Path) {
    fs::DirBuilder::new()
        .mode(0o700)
        .create(path)
        .expect("create directory");
}

fn urls() -> (String, String) {
    let owner = std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL");
    let app = std::env::var("TEST_APP_DATABASE_URL").expect("TEST_APP_DATABASE_URL");
    db_guard::assert_dedicated_test_databases(&owner, &app);
    (owner, app)
}

fn psql(owner_url: &str, arguments: &[&str]) {
    let output = Command::new("psql")
        .arg(owner_url)
        .args(["-X", "-q", "-v", "ON_ERROR_STOP=1"])
        .args(arguments)
        .output()
        .expect("psql must be in PATH");
    assert!(output.status.success(), "psql failed");
}

/// Whether the production Web at 686b8bd could start, and the extra privileges
/// the check file lists, run as the Web role itself.
fn old_web_check(app_url: &str) -> (bool, Vec<String>) {
    let output = Command::new("psql")
        .arg(app_url.replacen("slacklogger_app", WEB, 1))
        .args(["-X", "-q", "-v", "ON_ERROR_STOP=1", "-f"])
        .arg(grant_file("web_role_check_686b8bd.sql"))
        .output()
        .expect("psql must be in PATH");
    assert!(output.status.success(), "the startup check file failed");
    let text = String::from_utf8(output.stdout).expect("check output");
    let allowed = match text.lines().next() {
        Some("old_web_startup_allowed=true") => true,
        Some("old_web_startup_allowed=false") => false,
        other => panic!("unexpected check result {other:?}"),
    };
    let extra = text
        .lines()
        .skip(1)
        .map(|line| line.strip_prefix("extra=").expect("extra line").to_owned())
        .collect();
    (allowed, extra)
}

fn grant_file(name: &str) -> String {
    format!(
        "{}/../../scripts/ops/owner-grants/{name}",
        env!("CARGO_MANIFEST_DIR")
    )
}

/// The Web role as production grants it, then the attachment grant files.
async fn web_pool(owner_url: &str, app_url: &str) -> PgPool {
    let owner = PgPool::connect(owner_url).await.expect("owner");
    PgStore::migrate(&owner).await.expect("migrate");
    for role in ["slacklogger_attachment_importer", WEB] {
        sqlx::query(&format!(
            "DO $$ BEGIN
               IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = '{role}') THEN
                 CREATE ROLE {role} LOGIN PASSWORD 'synthetic';
               END IF;
             END $$"
        ))
        .execute(&owner)
        .await
        .expect("synthetic role");
    }
    for statement in [
        format!("REVOKE ALL ON ALL TABLES IN SCHEMA public FROM {WEB}"),
        format!("GRANT USAGE ON SCHEMA public TO {WEB}"),
        format!("GRANT SELECT ON ALL TABLES IN SCHEMA public TO {WEB}"),
        format!("REVOKE SELECT ON file_objects, file_access_log FROM {WEB}"),
        format!(
            "GRANT INSERT (id, principal_id, token_digest, expires_at, slack_identity_link_id,
                           browser_workspace_id, browser_generation) ON sessions TO {WEB}"
        ),
        format!("GRANT UPDATE (revoked_at) ON sessions TO {WEB}"),
        // From private_channel_policy_grants.sql.
        format!("GRANT EXECUTE ON FUNCTION public.channel_kind_admitted(uuid, text) TO {WEB}"),
    ] {
        sqlx::query(&statement)
            .execute(&owner)
            .await
            .expect("synthetic grant");
    }
    psql(
        owner_url,
        &["-v", "apply=1", "-f", &grant_file("attachments_grants.sql")],
    );
    psql(
        owner_url,
        &[
            "-v",
            "apply=1",
            "-f",
            &grant_file("attachments_web_log_grant.sql"),
        ],
    );
    let url = app_url.replacen("slacklogger_app", WEB, 1);
    PgPoolOptions::new()
        .max_connections(8)
        .connect(&url)
        .await
        .expect("web role")
}

/// Answers every lookup with one session until `allowed` lookups were made.
struct Sessions {
    principal: BrowserSessionPrincipal,
    allowed: AtomicUsize,
}

impl Sessions {
    fn new(principal: BrowserSessionPrincipal) -> Arc<Self> {
        Arc::new(Self {
            principal,
            allowed: AtomicUsize::new(usize::MAX),
        })
    }
}

#[async_trait]
impl BrowserSessionStore for Sessions {
    async fn issue(
        &self,
        _identity: &VerifiedSlackIdentity,
        _ttl: Duration,
    ) -> Result<IssuedBrowserSession, AuthError> {
        Err(AuthError::Rejected)
    }

    async fn authenticate(&self, _digest: &[u8; 32]) -> Result<BrowserSessionPrincipal, AuthError> {
        match self
            .allowed
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                left.checked_sub(1)
            }) {
            Ok(_) => Ok(self.principal),
            Err(_) => Err(AuthError::Rejected),
        }
    }

    async fn logout(&self, _digest: &[u8; 32]) -> Result<(), AuthError> {
        Err(AuthError::Rejected)
    }
}

/// One synthetic workspace: the viewer is a member of `joined` only.
struct World {
    owner: PgPool,
    directory: Directory,
    identity: X25519Identity,
    principal: BrowserSessionPrincipal,
    joined: Uuid,
    other: Uuid,
    team: String,
    slack_user: String,
    messages: AtomicUsize,
}

struct Stored {
    file_id: Uuid,
    content: Vec<u8>,
}

impl World {
    async fn new(owner_url: &str) -> Self {
        use age::secrecy::ExposeSecret;
        let owner = PgPool::connect(owner_url).await.expect("owner");
        let directory = Directory::new();
        private_directory(&directory.0.join("objects"));
        let identity = X25519Identity::generate();
        let key = directory.0.join("identity");
        fs::write(&key, identity.to_string().expose_secret()).expect("identity file");
        fs::set_permissions(&key, std::os::unix::fs::PermissionsExt::from_mode(0o600))
            .expect("identity mode");
        let suffix = Uuid::new_v4().simple().to_string().to_uppercase();
        let world = Self {
            owner,
            directory,
            identity,
            principal: BrowserSessionPrincipal {
                principal_id: Uuid::new_v4(),
                workspace_id: Uuid::new_v4(),
                identity_link_id: Uuid::new_v4(),
            },
            joined: Uuid::new_v4(),
            other: Uuid::new_v4(),
            team: format!("T{suffix}"),
            slack_user: format!("U{suffix}"),
            messages: AtomicUsize::new(0),
        };
        let BrowserSessionPrincipal {
            principal_id,
            workspace_id,
            identity_link_id,
        } = world.principal;
        let owner = &world.owner;
        sqlx::query("INSERT INTO principals (id, display_name, status) VALUES ($1, 'Synthetic viewer', 'enabled')")
            .bind(principal_id)
            .execute(owner)
            .await
            .expect("principal");
        sqlx::query("INSERT INTO workspaces (id, slack_team_id, display_name, state) VALUES ($1, $2, 'Synthetic', 'enabled')")
            .bind(workspace_id)
            .bind(&world.team)
            .execute(owner)
            .await
            .expect("workspace");
        sqlx::query("INSERT INTO slack_users (workspace_id, slack_user_id, display_name, deleted) VALUES ($1, $2, 'Synthetic', false)")
            .bind(workspace_id)
            .bind(&world.slack_user)
            .execute(owner)
            .await
            .expect("slack user");
        sqlx::query("INSERT INTO slack_identity_links (id, principal_id, workspace_id, slack_user_id, verified_at) VALUES ($1, $2, $3, $4, now())")
            .bind(identity_link_id)
            .bind(principal_id)
            .bind(workspace_id)
            .bind(&world.slack_user)
            .execute(owner)
            .await
            .expect("identity link");
        for (channel, name) in [(world.joined, "joined"), (world.other, "other")] {
            sqlx::query("INSERT INTO channels (id, workspace_id, slack_channel_id, name, kind, collected) VALUES ($1, $2, $3, $4, 'public', true)")
                .bind(channel)
                .bind(workspace_id)
                .bind(format!("C{}", channel.simple().to_string().to_uppercase()))
                .bind(format!("synthetic-{name}"))
                .execute(owner)
                .await
                .expect("channel");
            sqlx::query("INSERT INTO collection_targets (workspace_id, channel_id, approved_scope, enabled) VALUES ($1, $2, 'messages', true)")
                .bind(workspace_id)
                .bind(channel)
                .execute(owner)
                .await
                .expect("collection target");
        }
        sqlx::query("INSERT INTO memberships (workspace_id, channel_id, slack_user_id, state, checked_at, fresh_until) VALUES ($1, $2, $3, 'active', now(), now() + interval '1 hour')")
            .bind(workspace_id)
            .bind(world.joined)
            .bind(&world.slack_user)
            .execute(owner)
            .await
            .expect("membership");
        world
    }

    async fn membership(&self, state: &str, fresh_for_seconds: i64) {
        sqlx::query("UPDATE memberships SET state = $1, fresh_until = now() + make_interval(secs => $2) WHERE workspace_id = $3")
            .bind(state)
            .bind(fresh_for_seconds as f64)
            .bind(self.principal.workspace_id)
            .execute(&self.owner)
            .await
            .expect("membership change");
    }

    async fn message(&self, channel: Uuid, state: &str) -> Uuid {
        let id = Uuid::new_v4();
        let micros = 1_703_000_000_000_000_i64
            + self.messages.fetch_add(1, Ordering::SeqCst) as i64 * 1_000_000;
        sqlx::query(
            "INSERT INTO messages
                (id, workspace_id, channel_id, source_team_id, source_channel_id, source_ts,
                 source_ts_micros, author_slack_user_id, body_text, state, content_version,
                 source_version_micros, content_hash, created_at)
             VALUES ($1, $2, $3, $4,
                     (SELECT slack_channel_id FROM channels WHERE id = $3), $5, $6, $7,
                     'synthetic', $8, 'v1', $6, '\\x00', now())",
        )
        .bind(id)
        .bind(self.principal.workspace_id)
        .bind(channel)
        .bind(&self.team)
        .bind(format!("{}.000000", micros / 1_000_000))
        .bind(micros)
        .bind(&self.slack_user)
        .bind(state)
        .execute(&self.owner)
        .await
        .expect("message");
        id
    }

    /// A `files` row linked to messages, stored and listed in the ledger.
    async fn file(
        &self,
        content: Vec<u8>,
        mime: &str,
        messages: &[Uuid],
        released: bool,
    ) -> Stored {
        let (file_id, _) = self
            .file_from(&mut &content[..], mime, messages, released, None)
            .await;
        Stored { file_id, content }
    }

    /// `recorded_checksum` replaces the plaintext digest in both rows, to make
    /// a stored object that fails its last check.
    async fn file_from(
        &self,
        source: &mut dyn Read,
        mime: &str,
        messages: &[Uuid],
        released: bool,
        recorded_checksum: Option<[u8; 32]>,
    ) -> (Uuid, SealedObject) {
        let file_id = Uuid::new_v4();
        let object = Uuid::new_v4();
        let slack_file_id = format!("F{}", file_id.simple().to_string().to_uppercase());
        let recovery = X25519Identity::generate().to_public();
        let sealed = ObjectRoot::open(self.directory.0.join("objects"), ObjectLimits::default())
            .expect("object root")
            .seal(
                self.principal.workspace_id,
                object,
                &RecipientPair::new(self.identity.to_public(), recovery).expect("recipients"),
                source,
            )
            .expect("seal");
        let checksum = recorded_checksum.unwrap_or(sealed.content_sha256);
        sqlx::query(
            "INSERT INTO file_objects
                (workspace_id, object_ref, slack_file_id, origin, hold_reason, content_bytes,
                 content_sha256, content_kind, object_bytes, object_sha256, crypto_format,
                 key_version)
             VALUES ($1, $2, $3, 'fetched', 'not_ready', $4, $5, $6, $7, $8, 'age-v1',
                     'synthetic-v1')",
        )
        .bind(self.principal.workspace_id)
        .bind(object.to_string())
        .bind(&slack_file_id)
        .bind(sealed.content_bytes as i64)
        .bind(checksum.as_slice())
        .bind(sealed.content_kind.as_str())
        .bind(sealed.object_bytes as i64)
        .bind(sealed.object_sha256.as_slice())
        .execute(&self.owner)
        .await
        .expect("ledger row");
        if released {
            sqlx::query("UPDATE file_objects SET hold_reason = NULL WHERE object_ref = $1")
                .bind(object.to_string())
                .execute(&self.owner)
                .await
                .expect("release");
        }
        sqlx::query(
            "INSERT INTO files
                (id, workspace_id, slack_file_id, name, mime_type, size_bytes, object_ref,
                 checksum, crypto_format, key_version, state)
             VALUES ($1, $2, $3, '合成.bin', $4, $5, $6, $7, 'age-v1', 'synthetic-v1', 'ready')",
        )
        .bind(file_id)
        .bind(self.principal.workspace_id)
        .bind(&slack_file_id)
        .bind(mime)
        .bind(sealed.content_bytes as i64)
        .bind(object.to_string())
        .bind(checksum.as_slice())
        .execute(&self.owner)
        .await
        .expect("file");
        self.link(file_id, messages).await;
        (file_id, sealed)
    }

    async fn object_path(&self, file_id: Uuid) -> PathBuf {
        let object: String = sqlx::query_scalar("SELECT object_ref FROM files WHERE id = $1")
            .bind(file_id)
            .fetch_one(&self.owner)
            .await
            .expect("object reference");
        ObjectRoot::open(self.directory.0.join("objects"), ObjectLimits::default())
            .expect("object root")
            .object_path(
                self.principal.workspace_id,
                object.parse().expect("object id"),
            )
    }

    async fn pending_file(&self, message: Uuid) -> Uuid {
        let file_id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO files (id, workspace_id, slack_file_id, name, size_bytes, state)
             VALUES ($1, $2, $3, 'pending.bin', 1, 'pending')",
        )
        .bind(file_id)
        .bind(self.principal.workspace_id)
        .bind(format!("F{}", file_id.simple().to_string().to_uppercase()))
        .execute(&self.owner)
        .await
        .expect("pending file");
        self.link(file_id, &[message]).await;
        file_id
    }

    async fn link(&self, file_id: Uuid, messages: &[Uuid]) {
        for message in messages {
            sqlx::query("INSERT INTO message_files (message_id, file_id) VALUES ($1, $2)")
                .bind(message)
                .bind(file_id)
                .execute(&self.owner)
                .await
                .expect("link");
        }
    }

    fn delivery(&self, limits: DeliveryLimits) -> AttachmentDelivery {
        AttachmentDelivery::with_limits(
            self.directory.0.join("objects"),
            ObjectLimits::default(),
            KeySource::IdentityFile(self.directory.0.join("identity")),
            limits,
        )
    }

    fn app(&self, pool: &PgPool, sessions: Arc<Sessions>, delivery: AttachmentDelivery) -> Router {
        let store = PgStore::new(pool.clone(), vec![9; 32]).expect("store");
        browser_router_with_features(store, sessions, ORIGIN, None, Some(delivery)).expect("router")
    }

    fn path(&self, file_id: Uuid) -> String {
        format!(
            "/api/v1/workspaces/{}/files/{file_id}/content",
            self.principal.workspace_id
        )
    }

    /// Log rows added since the last call: outcome and file ID.
    async fn logged(&self, after: &mut i64) -> Vec<(String, Option<Uuid>)> {
        let rows = sqlx::query(
            "SELECT id, workspace_id, outcome, file_id FROM file_access_log
             WHERE principal_id = $1 AND id > $2 ORDER BY id",
        )
        .bind(self.principal.principal_id)
        .bind(*after)
        .fetch_all(&self.owner)
        .await
        .expect("log rows");
        rows.iter()
            .map(|row| {
                *after = row.get("id");
                assert_eq!(
                    row.get::<Uuid, _>("workspace_id"),
                    self.principal.workspace_id
                );
                (row.get("outcome"), row.get("file_id"))
            })
            .collect()
    }
}

fn get(path: &str) -> axum::http::request::Builder {
    Request::builder()
        .uri(path)
        .header(header::COOKIE, format!("{SESSION_COOKIE}={SECRET}"))
}

async fn send(app: &Router, request: axum::http::request::Builder) -> Response {
    app.clone()
        .oneshot(request.body(Body::empty()).expect("request"))
        .await
        .expect("response")
}

async fn body(response: Response) -> Vec<u8> {
    response
        .into_body()
        .collect()
        .await
        .expect("complete body")
        .to_bytes()
        .to_vec()
}

async fn refused(response: Response, status: StatusCode, code: &str, secret: &[u8]) {
    assert_eq!(response.status(), status);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let bytes = body(response).await;
    if !secret.is_empty() {
        assert!(!bytes.windows(secret.len()).any(|window| window == secret));
    }
    if !code.is_empty() {
        let value: serde_json::Value = serde_json::from_slice(&bytes).expect("error envelope");
        assert_eq!(value["error"]["code"], code);
    }
}

#[tokio::test]
#[ignore = "requires the dedicated synthetic database and psql"]
async fn browser_attachment_route_authorizes_records_and_verifies() {
    let (owner_url, app_url) = urls();
    let web = web_pool(&owner_url, &app_url).await;
    let sessions_check = PgBrowserSessions::new(web.clone());
    assert_eq!(sessions_check.check_role().await, Ok(()));

    let world = World::new(&owner_url).await;
    let here = world.message(world.joined, "visible").await;
    let elsewhere = world.message(world.other, "visible").await;
    let gone = world.message(world.joined, "deleted").await;
    let secret = b"synthetic attachment body".to_vec();
    let text = world
        .file(secret.clone(), "text/plain", &[here], true)
        .await;
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    png.extend_from_slice(b"synthetic pixels");
    let image = world.file(png, "image/png", &[here], true).await;
    let hidden = world
        .file(secret.clone(), "text/plain", &[elsewhere], true)
        .await;
    let both = world
        .file(secret.clone(), "text/plain", &[elsewhere, here], true)
        .await;
    let deleted = world
        .file(secret.clone(), "text/plain", &[gone], true)
        .await;
    let held = world
        .file(secret.clone(), "text/plain", &[here], false)
        .await;
    let pending = world.pending_file(here).await;
    let sessions = Sessions::new(world.principal);
    let app = world.app(
        &web,
        sessions.clone(),
        world.delivery(DeliveryLimits::default()),
    );
    let mut seen = 0;
    assert!(world.logged(&mut seen).await.is_empty());

    let response = send(&app, get(&world.path(text.file_id))).await;
    assert_eq!(response.status(), StatusCode::OK);
    let headers = response.headers();
    assert_eq!(headers[header::CONTENT_TYPE], "application/octet-stream");
    assert_eq!(
        headers[header::CONTENT_DISPOSITION],
        "attachment; filename=\"__.bin\"; filename*=UTF-8''%E5%90%88%E6%88%90.bin"
    );
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert_eq!(headers["x-content-type-options"], "nosniff");
    assert_eq!(
        headers["content-security-policy"],
        "default-src 'none'; sandbox"
    );
    assert_eq!(headers["cross-origin-resource-policy"], "same-origin");
    assert!(headers.contains_key("x-request-id"));
    assert!(body(response).await == text.content);
    assert_eq!(
        world.logged(&mut seen).await,
        [("served".to_owned(), Some(text.file_id))]
    );

    let response = send(&app, get(&world.path(image.file_id))).await;
    assert_eq!(response.headers()[header::CONTENT_TYPE], "image/png");
    assert!(
        response.headers()[header::CONTENT_DISPOSITION]
            .to_str()
            .unwrap()
            .starts_with("inline; ")
    );
    assert!(body(response).await == image.content);
    // A member of one of the channels that show the file.
    let response = send(&app, get(&world.path(both.file_id))).await;
    assert!(body(response).await == both.content);
    assert_eq!(world.logged(&mut seen).await.len(), 2);

    for file_id in [hidden.file_id, deleted.file_id, Uuid::new_v4()] {
        let response = send(&app, get(&world.path(file_id))).await;
        refused(
            response,
            StatusCode::NOT_FOUND,
            "resource_not_found",
            &secret,
        )
        .await;
        assert_eq!(world.logged(&mut seen).await, [("denied".to_owned(), None)]);
    }
    let foreign = format!(
        "/api/v1/workspaces/{}/files/{}/content",
        Uuid::new_v4(),
        text.file_id
    );
    refused(
        send(&app, get(&foreign)).await,
        StatusCode::NOT_FOUND,
        "resource_not_found",
        &secret,
    )
    .await;
    assert_eq!(world.logged(&mut seen).await, [("denied".to_owned(), None)]);

    // A held object is hidden like a file the viewer cannot see.
    refused(
        send(&app, get(&world.path(held.file_id))).await,
        StatusCode::NOT_FOUND,
        "resource_not_found",
        &secret,
    )
    .await;
    assert_eq!(world.logged(&mut seen).await, [("denied".to_owned(), None)]);
    refused(
        send(&app, get(&world.path(pending))).await,
        StatusCode::SERVICE_UNAVAILABLE,
        "attachment_unavailable",
        &secret,
    )
    .await;
    assert_eq!(
        world.logged(&mut seen).await,
        [("unavailable".to_owned(), Some(pending))]
    );

    for (state, fresh_for) in [("inactive", 3600), ("unknown", 3600), ("active", -1)] {
        world.membership(state, fresh_for).await;
        let response = send(&app, get(&world.path(text.file_id))).await;
        refused(
            response,
            StatusCode::NOT_FOUND,
            "resource_not_found",
            &secret,
        )
        .await;
    }
    world.membership("active", 3600).await;
    assert_eq!(world.logged(&mut seen).await.len(), 3);

    for sites in [
        vec!["cross-site"],
        vec!["same-site"],
        vec!["same-origin", "same-origin"],
    ] {
        let mut request = get(&world.path(text.file_id));
        for site in sites {
            request = request.header("sec-fetch-site", site);
        }
        refused(
            send(&app, request).await,
            StatusCode::FORBIDDEN,
            "operation_forbidden",
            &secret,
        )
        .await;
        assert_eq!(world.logged(&mut seen).await, [("denied".to_owned(), None)]);
    }
    for site in ["same-origin", "none"] {
        let response = send(
            &app,
            get(&world.path(text.file_id)).header("sec-fetch-site", site),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
    }
    assert_eq!(world.logged(&mut seen).await.len(), 2);

    // Refused before the delivery log: queries, HEAD and bearer credentials.
    let with_query = format!("{}?download=1", world.path(text.file_id));
    refused(
        send(&app, get(&with_query)).await,
        StatusCode::BAD_REQUEST,
        "invalid_query",
        &secret,
    )
    .await;
    let response = send(&app, get(&world.path(text.file_id)).method("HEAD")).await;
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    let response = send(
        &app,
        get(&world.path(text.file_id)).header(header::AUTHORIZATION, "Bearer synthetic"),
    )
    .await;
    refused(response, StatusCode::UNAUTHORIZED, "", &secret).await;
    assert!(world.logged(&mut seen).await.is_empty());

    // A range request gets the whole content.
    let response = send(
        &app,
        get(&world.path(text.file_id)).header(header::RANGE, "bytes=0-3"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(body(response).await == text.content);

    // Images requested together are all served.
    let mut requests = Vec::new();
    for _ in 0..20 {
        let app = app.clone();
        let path = world.path(image.file_id);
        requests.push(tokio::spawn(async move {
            let response = send(&app, get(&path)).await;
            let status = response.status();
            (status, body(response).await)
        }));
    }
    for request in requests {
        let (status, bytes) = request.await.expect("request task");
        assert_eq!(status, StatusCode::OK);
        assert!(bytes == image.content);
    }
    assert_eq!(world.logged(&mut seen).await.len(), 21);

    // The session is checked again before anything is returned.
    sessions.allowed.store(1, Ordering::SeqCst);
    let response = send(&app, get(&world.path(text.file_id))).await;
    refused(response, StatusCode::UNAUTHORIZED, "", &secret).await;
    sessions.allowed.store(usize::MAX, Ordering::SeqCst);
    // The log may overstate a delivery, never miss one.
    assert_eq!(world.logged(&mut seen).await.len(), 1);

    // Without a usable key only attachments fail.
    let keyless = world.app(
        &web,
        sessions.clone(),
        AttachmentDelivery::new(
            world.directory.0.join("objects"),
            ObjectLimits::default(),
            KeySource::IdentityFile(world.directory.0.join("absent")),
        ),
    );
    refused(
        send(&keyless, get(&world.path(text.file_id))).await,
        StatusCode::SERVICE_UNAVAILABLE,
        "attachment_unavailable",
        &secret,
    )
    .await;
    let response = send(&keyless, get("/api/v1/me")).await;
    assert_ne!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        world.logged(&mut seen).await,
        [("unavailable".to_owned(), Some(text.file_id))]
    );

    // Nothing is answered about a file when the log cannot be written.
    psql(
        &owner_url,
        &[
            "-v",
            "apply=1",
            "-f",
            &grant_file("attachments_web_log_revoke.sql"),
        ],
    );
    assert_eq!(sessions_check.check_role().await, Ok(()));
    // After the owner grants but before the log grant, the running Web starts.
    assert_eq!(old_web_check(&app_url), (true, Vec::new()));
    // A privilege that production default privileges might add stops it.
    for (grant, revoke, listed) in [
        (
            "GRANT INSERT ON file_objects TO slacklogger_trial_web",
            "REVOKE INSERT ON file_objects FROM slacklogger_trial_web",
            "table file_objects INSERT",
        ),
        (
            "GRANT USAGE ON SEQUENCE file_access_log_id_seq TO slacklogger_trial_web",
            "REVOKE USAGE ON SEQUENCE file_access_log_id_seq FROM slacklogger_trial_web",
            "sequence file_access_log_id_seq",
        ),
    ] {
        sqlx::query(grant)
            .execute(&world.owner)
            .await
            .expect("stray grant");
        let (allowed, extra) = old_web_check(&app_url);
        assert!(!allowed, "{grant}");
        assert!(extra.iter().any(|line| line == listed), "{extra:?}");
        sqlx::query(revoke)
            .execute(&world.owner)
            .await
            .expect("revoke stray grant");
        assert_eq!(old_web_check(&app_url), (true, Vec::new()), "{revoke}");
    }
    for file_id in [text.file_id, hidden.file_id, pending] {
        let response = send(&app, get(&world.path(file_id))).await;
        refused(
            response,
            StatusCode::SERVICE_UNAVAILABLE,
            "archive_unavailable",
            &secret,
        )
        .await;
    }
    assert!(world.logged(&mut seen).await.is_empty());

    // The role check admits exactly the four log columns.
    psql(
        &owner_url,
        &[
            "-v",
            "apply=1",
            "-f",
            &grant_file("attachments_web_log_grant.sql"),
        ],
    );
    assert_eq!(sessions_check.check_role().await, Ok(()));
    // With the log grant, a Web without this change no longer starts.
    let (allowed, extra) = old_web_check(&app_url);
    assert!(!allowed);
    assert_eq!(
        extra,
        [
            "column file_access_log.file_id INSERT",
            "column file_access_log.outcome INSERT",
            "column file_access_log.principal_id INSERT",
            "column file_access_log.workspace_id INSERT",
        ]
    );
    for (grant, revoke) in [
        (
            "GRANT INSERT ON file_access_log TO slacklogger_trial_web",
            "REVOKE INSERT ON file_access_log FROM slacklogger_trial_web",
        ),
        (
            "GRANT INSERT (occurred_at) ON file_access_log TO slacklogger_trial_web",
            "REVOKE INSERT (occurred_at) ON file_access_log FROM slacklogger_trial_web",
        ),
        (
            "GRANT UPDATE (outcome) ON file_access_log TO slacklogger_trial_web",
            "REVOKE UPDATE (outcome) ON file_access_log FROM slacklogger_trial_web",
        ),
        (
            "GRANT UPDATE (hold_reason) ON file_objects TO slacklogger_trial_web",
            "REVOKE UPDATE (hold_reason) ON file_objects FROM slacklogger_trial_web",
        ),
    ] {
        sqlx::query(grant)
            .execute(&world.owner)
            .await
            .expect("extra grant");
        assert_eq!(
            sessions_check.check_role().await,
            Err(AuthError::Configuration),
            "{grant}"
        );
        sqlx::query(revoke)
            .execute(&world.owner)
            .await
            .expect("revoke extra grant");
        // Revoking a table INSERT also revokes the column grants.
        psql(
            &owner_url,
            &[
                "-v",
                "apply=1",
                "-f",
                &grant_file("attachments_web_log_grant.sql"),
            ],
        );
        assert_eq!(sessions_check.check_role().await, Ok(()), "{revoke}");
    }
}

#[tokio::test]
#[ignore = "requires the dedicated synthetic database and psql"]
async fn browser_attachment_route_follows_the_private_channel_policy() {
    let (owner_url, app_url) = urls();
    let web = web_pool(&owner_url, &app_url).await;
    let world = World::new(&owner_url).await;
    let workspace = world.principal.workspace_id;
    sqlx::query("INSERT INTO private_channel_policies (workspace_id, enabled) VALUES ($1, true)")
        .bind(workspace)
        .execute(&world.owner)
        .await
        .expect("private channel policy");
    let (member, outsider) = (Uuid::new_v4(), Uuid::new_v4());
    for channel in [member, outsider] {
        sqlx::query("INSERT INTO channels (id, workspace_id, slack_channel_id, name, kind, collected) VALUES ($1, $2, $3, 'synthetic-private', 'private', true)")
            .bind(channel)
            .bind(workspace)
            .bind(format!("C{}", &channel.simple().to_string().to_uppercase()[..20]))
            .execute(&world.owner)
            .await
            .expect("private channel");
        sqlx::query("INSERT INTO collection_targets (workspace_id, channel_id, approved_scope, enabled) VALUES ($1, $2, 'messages', true)")
            .bind(workspace)
            .bind(channel)
            .execute(&world.owner)
            .await
            .expect("collection target");
    }
    sqlx::query("INSERT INTO memberships (workspace_id, channel_id, slack_user_id, state, checked_at, fresh_until) VALUES ($1, $2, $3, 'active', now(), now() + interval '1 hour')")
        .bind(workspace)
        .bind(member)
        .bind(&world.slack_user)
        .execute(&world.owner)
        .await
        .expect("private membership");
    let secret = b"synthetic private attachment".to_vec();
    let inside = world.message(member, "visible").await;
    let outside = world.message(outsider, "visible").await;
    let mine = world
        .file(secret.clone(), "text/plain", &[inside], true)
        .await;
    let theirs = world
        .file(secret.clone(), "text/plain", &[outside], true)
        .await;
    let app = world.app(
        &web,
        Sessions::new(world.principal),
        world.delivery(DeliveryLimits::default()),
    );
    let mut seen = 0;
    let hidden = |file_id| {
        let app = app.clone();
        let path = world.path(file_id);
        let secret = secret.clone();
        async move {
            refused(
                send(&app, get(&path)).await,
                StatusCode::NOT_FOUND,
                "resource_not_found",
                &secret,
            )
            .await;
        }
    };
    let served = async || {
        let response = send(&app, get(&world.path(mine.file_id))).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(body(response).await == mine.content);
    };

    served().await;
    hidden(theirs.file_id).await;
    assert_eq!(
        world.logged(&mut seen).await,
        [
            ("served".to_owned(), Some(mine.file_id)),
            ("denied".to_owned(), None)
        ]
    );

    // The policy alone refuses, even while the rows still say private.
    let guard = async |action: &str| {
        let statement = format!(
            "ALTER TABLE private_channel_policies {action} TRIGGER private_channel_policy_guard"
        );
        sqlx::query(&statement).execute(&world.owner).await
    };
    let policy = |enabled: bool| {
        sqlx::query("UPDATE private_channel_policies SET enabled = $2 WHERE workspace_id = $1")
            .bind(workspace)
            .bind(enabled)
            .execute(&world.owner)
    };
    guard("DISABLE").await.expect("without the retire trigger");
    policy(false).await.expect("disable the policy");
    guard("ENABLE").await.expect("restore the trigger");
    hidden(mine.file_id).await;
    policy(true).await.expect("enable the policy");
    served().await;

    // Turned off the way production does it, which also retires the channels.
    policy(false).await.expect("disable the policy");
    hidden(mine.file_id).await;
    policy(true).await.expect("enable the policy again");
    hidden(mine.file_id).await;
    let outcomes: Vec<String> = world
        .logged(&mut seen)
        .await
        .into_iter()
        .map(|(outcome, _)| outcome)
        .collect();
    assert_eq!(outcomes, ["denied", "served", "denied", "denied"]);
}

/// The extended session of the AI login reads what its member may read, with
/// the same log, and sends no `Sec-Fetch-Site`.
#[tokio::test]
#[ignore = "requires the dedicated synthetic database and psql"]
async fn browser_attachment_route_serves_the_ai_login_like_a_browser() {
    let (owner_url, app_url) = urls();
    let web = web_pool(&owner_url, &app_url).await;
    let world = World::new(&owner_url).await;
    let here = world.message(world.joined, "visible").await;
    let elsewhere = world.message(world.other, "visible").await;
    let secret = b"synthetic attachment for the AI login".to_vec();
    let mine = world
        .file(secret.clone(), "text/plain", &[here], true)
        .await;
    let theirs = world
        .file(secret.clone(), "text/plain", &[elsewhere], true)
        .await;
    let BrowserSessionPrincipal {
        principal_id,
        workspace_id,
        identity_link_id,
    } = world.principal;
    sqlx::query(
        "INSERT INTO browser_login_policies (slack_identity_link_id, enabled) VALUES ($1, true)",
    )
    .bind(identity_link_id)
    .execute(&world.owner)
    .await
    .expect("login policy");
    let browser = new_session_secret();
    sqlx::query(
        "INSERT INTO sessions (id, principal_id, token_digest, expires_at,
             slack_identity_link_id, browser_workspace_id, browser_generation)
         VALUES ($1, $2, $3, clock_timestamp() + interval '1 hour', $4, $5, 0)",
    )
    .bind(Uuid::new_v4())
    .bind(principal_id)
    .bind(session_digest(&browser).expect("digest").as_slice())
    .bind(identity_link_id)
    .bind(workspace_id)
    .execute(&world.owner)
    .await
    .expect("browser session");
    // The real store issues the extended session as the Web role.
    let sessions = PgBrowserSessions::new(web.clone());
    let extended = sessions
        .issue_extended(
            &session_digest(&browser).expect("digest"),
            Duration::from_secs(30 * 86_400),
        )
        .await
        .expect("extended session");
    let long_lived: bool = sqlx::query_scalar(
        "SELECT expires_at - created_at > interval '25 hours' FROM sessions WHERE token_digest = $1",
    )
    .bind(session_digest(extended.secret()).expect("digest").as_slice())
    .fetch_one(&world.owner)
    .await
    .expect("lifetime");
    assert!(long_lived);
    let store = PgStore::new(web.clone(), vec![9; 32]).expect("store");
    let app = browser_router_with_features(
        store,
        Arc::new(sessions),
        ORIGIN,
        None,
        Some(world.delivery(DeliveryLimits::default())),
    )
    .expect("router");
    let request = |file_id| {
        Request::builder().uri(world.path(file_id)).header(
            header::COOKIE,
            format!("{SESSION_COOKIE}={}", extended.secret()),
        )
    };
    let mut seen = 0;

    let response = send(&app, request(mine.file_id)).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(body(response).await == mine.content);
    refused(
        send(&app, request(theirs.file_id)).await,
        StatusCode::NOT_FOUND,
        "resource_not_found",
        &secret,
    )
    .await;
    assert_eq!(
        world.logged(&mut seen).await,
        [
            ("served".to_owned(), Some(mine.file_id)),
            ("denied".to_owned(), None)
        ]
    );
}

#[tokio::test]
#[ignore = "requires the dedicated synthetic database and psql"]
async fn browser_attachment_stream_is_authorized_while_it_runs() {
    let (owner_url, app_url) = urls();
    let web = web_pool(&owner_url, &app_url).await;
    let world = World::new(&owner_url).await;
    let here = world.message(world.joined, "visible").await;
    let content: Vec<u8> = (0..80 * CHUNK).map(|index| (index % 253) as u8).collect();
    let large = world.file(content, "application/zip", &[here], true).await;
    let sessions = Sessions::new(world.principal);
    let app = world.app(
        &web,
        sessions.clone(),
        world.delivery(DeliveryLimits {
            memory_max_bytes: CHUNK as u64,
            recheck_interval: Duration::ZERO,
            ..DeliveryLimits::default()
        }),
    );
    let mut seen = 0;

    let response = send(&app, get(&world.path(large.file_id))).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()[header::CONTENT_LENGTH],
        large.content.len().to_string()
    );
    assert!(body(response).await == large.content);

    for change in ["membership", "message", "session"] {
        let response = send(&app, get(&world.path(large.file_id))).await;
        assert_eq!(response.status(), StatusCode::OK);
        let mut stream = response.into_body();
        let first = stream
            .frame()
            .await
            .expect("first frame")
            .expect("first chunk");
        let mut received = first.into_data().expect("data").len();
        match change {
            "membership" => world.membership("inactive", 3600).await,
            "message" => {
                sqlx::query("UPDATE messages SET state = 'deleted' WHERE id = $1")
                    .bind(here)
                    .execute(&world.owner)
                    .await
                    .expect("delete message");
            }
            _ => sessions.allowed.store(0, Ordering::SeqCst),
        }
        let mut failed = false;
        while let Some(frame) = stream.frame().await {
            match frame {
                Ok(frame) => received += frame.into_data().expect("data").len(),
                Err(_) => {
                    failed = true;
                    break;
                }
            }
        }
        assert!(failed, "{change}");
        assert!(received < large.content.len(), "{change}");
        world.membership("active", 3600).await;
        sqlx::query("UPDATE messages SET state = 'visible' WHERE id = $1")
            .bind(here)
            .execute(&world.owner)
            .await
            .expect("restore message");
        sessions.allowed.store(usize::MAX, Ordering::SeqCst);
    }
    let served = ("served".to_owned(), Some(large.file_id));
    assert_eq!(world.logged(&mut seen).await, vec![served; 4]);
}

/// Incompressible synthetic bytes produced without holding them in memory.
struct Synthetic {
    state: u64,
    remaining: u64,
}

impl Read for Synthetic {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let length = (buffer.len() as u64).min(self.remaining) as usize;
        for chunk in buffer[..length].chunks_mut(8) {
            self.state ^= self.state << 13;
            self.state ^= self.state >> 7;
            self.state ^= self.state << 17;
            chunk.copy_from_slice(&self.state.to_le_bytes()[..chunk.len()]);
        }
        self.remaining -= length as u64;
        Ok(length)
    }
}

fn resident_bytes() -> u64 {
    fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            let line = status.lines().find(|line| line.starts_with("VmRSS:"))?;
            line.split_whitespace().nth(1)?.parse::<u64>().ok()
        })
        .map_or(0, |kib| kib * 1024)
}

/// The largest resident size seen while it runs.
struct PeakMemory {
    stop: Arc<AtomicBool>,
    peak: Arc<AtomicU64>,
    thread: std::thread::JoinHandle<()>,
}

impl PeakMemory {
    fn watch() -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let peak = Arc::new(AtomicU64::new(resident_bytes()));
        let (stopping, seen) = (stop.clone(), peak.clone());
        let thread = std::thread::spawn(move || {
            while !stopping.load(Ordering::SeqCst) {
                seen.fetch_max(resident_bytes(), Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        Self { stop, peak, thread }
    }

    fn finish(self) -> u64 {
        self.stop.store(true, Ordering::SeqCst);
        self.thread.join().expect("memory watcher");
        self.peak.load(Ordering::SeqCst)
    }
}

struct Download {
    exit: Option<i32>,
    status: u16,
    first_byte: Duration,
    total: Duration,
    bytes: u64,
    sha256: [u8; 32],
}

/// `curl` over TCP, hashing what arrives without keeping it.
async fn curl(url: String, rate: Option<u64>) -> Download {
    let mut command = tokio::process::Command::new("curl");
    command
        .args(["-s", "-o", "-", "--max-time", "600", "-w"])
        .arg("%{stderr}%{http_code} %{time_starttransfer}")
        .arg("-H")
        .arg(format!("Cookie: {SESSION_COOKIE}={SECRET}"));
    if let Some(rate) = rate {
        command.arg("--limit-rate").arg(rate.to_string());
    }
    let started = Instant::now();
    let mut child = command
        .arg(url)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("curl must be in PATH");
    let mut stdout = child.stdout.take().expect("curl output");
    let mut hash = Sha256::new();
    let mut bytes = 0;
    let mut buffer = vec![0_u8; 256 * 1024];
    loop {
        let read = stdout.read(&mut buffer).await.expect("read curl output");
        if read == 0 {
            break;
        }
        hash.update(&buffer[..read]);
        bytes += read as u64;
    }
    let output = child.wait_with_output().await.expect("curl exit");
    let report = String::from_utf8_lossy(&output.stderr);
    let mut fields = report.split_whitespace();
    Download {
        exit: output.status.code(),
        status: fields.next().and_then(|v| v.parse().ok()).expect("status"),
        first_byte: Duration::from_secs_f64(
            fields.next().and_then(|v| v.parse().ok()).expect("time"),
        ),
        total: started.elapsed(),
        bytes,
        sha256: hash.finalize().into(),
    }
}

/// Over real TCP with the production limits. The size is 64 MiB unless
/// `SLACKLOGGER_LARGE_ATTACHMENT_BYTES` sets it, for example 1073741824.
/// Use `--release` for 1 GiB: a debug build sends only a few MB/s.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the dedicated synthetic database, psql and curl"]
async fn browser_attachment_large_download_over_tcp() {
    const MIB: u64 = 1024 * 1024;
    let size: u64 = std::env::var("SLACKLOGGER_LARGE_ATTACHMENT_BYTES")
        .map(|value| value.parse().expect("size in bytes"))
        .unwrap_or(64 * MIB);
    assert!(size > 32 * MIB, "the size must use the streaming path");
    let (owner_url, app_url) = urls();
    let web = web_pool(&owner_url, &app_url).await;
    let world = World::new(&owner_url).await;
    let here = world.message(world.joined, "visible").await;
    let synthetic = |seed| Synthetic {
        state: seed,
        remaining: size,
    };
    let (large, sealed) = world
        .file_from(&mut synthetic(1), "application/zip", &[here], true, None)
        .await;
    let (mismatched, _) = world
        .file_from(
            &mut synthetic(2),
            "application/zip",
            &[here],
            true,
            Some([7; 32]),
        )
        .await;
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    png.extend_from_slice(&[3; 200 * 1024]);
    let image = world.file(png, "image/png", &[here], true).await;
    let app = world.app(
        &web,
        Sessions::new(world.principal),
        world.delivery(DeliveryLimits::default()),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("loopback listener");
    let base = format!("http://{}", listener.local_addr().expect("address"));
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let url = |file_id| format!("{base}{}", world.path(file_id));
    let baseline = resident_bytes();
    assert!(baseline > 0, "resident size must be readable");

    let memory = PeakMemory::watch();
    let fast = curl(url(large), None).await;
    let fast_peak = memory.finish();
    assert_eq!((fast.exit, fast.status, fast.bytes), (Some(0), 200, size));
    assert!(fast.sha256 == sealed.content_sha256);
    assert!(fast.first_byte < Duration::from_secs(90));

    // Two slow readers hold both slots: images still arrive, a third large
    // download is refused, and both slow ones complete.
    let rate = size / 14;
    let memory = PeakMemory::watch();
    let slow: Vec<_> = (0..2)
        .map(|_| tokio::spawn(curl(url(large), Some(rate))))
        .collect();
    tokio::time::sleep(Duration::from_secs(3)).await;
    let during = curl(url(image.file_id), None).await;
    assert_eq!(
        (during.status, during.bytes),
        (200, image.content.len() as u64)
    );
    assert!(during.total < Duration::from_secs(3));
    let third = curl(url(large), None).await;
    assert_eq!(third.status, 503);
    assert!(third.bytes < 1024);
    for download in slow {
        let download = download.await.expect("slow download");
        assert_eq!(
            (download.exit, download.status, download.bytes),
            (Some(0), 200, size)
        );
        assert!(download.sha256 == sealed.content_sha256);
        assert!(
            download.total >= Duration::from_secs(10),
            "{:?}",
            download.total
        );
    }
    let slow_peak = memory.finish();

    // A stored object that fails its last check ends short of the length.
    let short = curl(url(mismatched), None).await;
    assert_eq!(short.status, 200);
    assert_ne!(short.exit, Some(0));
    assert!(short.bytes < size);

    // Damaged ciphertext is refused before the response starts.
    let mut object = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(world.object_path(large).await)
        .expect("object file");
    object.seek(SeekFrom::End(-1)).expect("seek");
    let mut byte = [0_u8];
    object.read_exact(&mut byte).expect("read byte");
    object.seek(SeekFrom::End(-1)).expect("seek");
    object.write_all(&[byte[0] ^ 1]).expect("damage");
    drop(object);
    let damaged = curl(url(large), None).await;
    assert_eq!(damaged.status, 503);
    assert!(damaged.bytes < 1024);
    server.abort();

    let growth = fast_peak.max(slow_peak).saturating_sub(baseline);
    println!(
        "large-download: bytes={size} first_byte_ms={} fast_ms={} slow_rate_bytes_per_s={rate} \
         rss_baseline_mib={} rss_growth_fast_mib={} rss_growth_two_slow_mib={}",
        fast.first_byte.as_millis(),
        fast.total.as_millis(),
        baseline / MIB,
        fast_peak.saturating_sub(baseline) / MIB,
        slow_peak.saturating_sub(baseline) / MIB,
    );
    // Holding a file in memory would grow by at least its size.
    assert!(growth < 48 * MIB, "resident growth {} MiB", growth / MIB);
}
