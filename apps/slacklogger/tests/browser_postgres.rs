//! Opt-in synthetic PostgreSQL acceptance: Mac OpenCode temp or isolated Linux TDE.
//! Parent provisions a fresh DB, owner + dedicated web role, vector extension files,
//! and a Unix-only PG listener on port 65432. Run this ignored test with --test-threads=1.
//! Linux also requires the explicit versions/extensions and witness in synthetic_postgres.
//! No HTTP listener/client is used, and failed fixtures are deliberately retained.
#![cfg(unix)]

#[path = "support/synthetic_postgres.rs"]
mod synthetic_postgres;

use archive_adapters::{
    PgBrowserSessions, PgStore,
    avatars::{AvatarImage, candidates, store_avatar},
};
use archive_auth::{
    AuthError, CALLBACK_PATH, SLACK_AUTHORIZE_URL, SLACK_ISSUER, SLACK_JWKS_URL, SLACK_TOKEN_URL,
    credentials::SlackOidcCredentials,
    login::{LoginConfig, LoginService},
    oidc::{OidcHttpTransport, SlackOidcProvider},
    session::session_digest,
    web,
};
use async_trait::async_trait;
use axum::{
    Router,
    body::{Body, to_bytes},
    extract::Request,
    http::header,
    response::Response,
};
use openidconnect::{
    AccessToken, AdditionalClaims, HttpRequest, HttpResponse, IdToken, IdTokenClaims, JsonWebKeyId,
    PrivateSigningKey,
    core::{
        CoreGenderClaim, CoreJsonWebKeySet, CoreJweContentEncryptionAlgorithm,
        CoreJwsSigningAlgorithm, CoreRsaPrivateSigningKey,
    },
    http,
    url::{Url, form_urlencoded},
};
use rsa::pkcs1::{EncodeRsaPrivateKey, LineEnding};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{
    ConnectOptions, PgPool,
    postgres::{PgConnectOptions, PgPoolOptions, PgSslMode},
};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tower::ServiceExt;
use uuid::Uuid;

const PUBLIC: &str = "https://slacklogger.team-logbook.workers.dev";
const CLIENT: &str = "100000.200000";
const SECRET: &str = "synthetic-only-secret";
const CODE: &str = "synthetic-code+&=encoded";
const ACCESS: &str = "synthetic-only-access";
const INSERT_COLUMNS: &str = "id,principal_id,token_digest,expires_at,slack_identity_link_id,browser_workspace_id,browser_generation";

// Never attach raw SQL, response, query, cookie, JWT, or signing-key Debug output.
#[track_caller]
fn checked<T, E>(result: Result<T, E>) -> T {
    result.ok().expect("synthetic acceptance operation failed")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    socket_dir: PathBuf,
    data_dir: PathBuf,
    database: String,
    owner_user: String,
    web_user: String,
}

fn config(admission: &synthetic_postgres::Admission) -> Config {
    assert!(
        std::env::var("SLACKLOGGER_AUTH_M2_SYNTHETIC")
            .ok()
            .as_deref()
            == Some("1"),
        "explicit synthetic opt-in required"
    );
    let path = PathBuf::from(
        std::env::var_os("SLACKLOGGER_AUTH_M2_FIXTURE").expect("synthetic fixture config required"),
    );
    let bytes = admission.read_config(&path);
    let cfg: Config = checked(serde_json::from_slice(&bytes));
    admission.directories(&cfg.socket_dir, &cfg.data_dir);
    let identifier = |s: &str| {
        !s.is_empty()
            && s.len() <= 63
            && s.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    };
    assert!(
        identifier(&cfg.database)
            && cfg.database.starts_with("slacklogger_auth_m2_")
            && cfg.database.len() > "slacklogger_auth_m2_".len(),
        "invalid fixture database"
    );
    assert!(
        cfg.owner_user == "slacklogger_m2_owner",
        "invalid fixture owner"
    );
    assert!(
        identifier(&cfg.web_user)
            && cfg.web_user.starts_with("slacklogger_m2_web_")
            && cfg.web_user.len() > "slacklogger_m2_web_".len(),
        "invalid fixture web role"
    );
    cfg
}

async fn connect(cfg: &Config, user: &str) -> PgPool {
    // An absolute host directory selects PostgreSQL's Unix socket transport only.
    let options = PgConnectOptions::new_without_pgpass()
        .host(cfg.socket_dir.to_str().expect("invalid socket directory"))
        .port(65432)
        .database(&cfg.database)
        .username(user)
        .password("")
        .ssl_mode(PgSslMode::Disable)
        .options([
            ("statement_timeout", "10000"),
            ("lock_timeout", "5000"),
            ("search_path", "public"),
        ])
        .disable_statement_logging();
    checked(
        PgPoolOptions::new()
            .max_connections(3)
            .acquire_timeout(Duration::from_secs(5))
            .connect_with(options)
            .await,
    )
}

async fn sql(pool: &PgPool, statement: &str) {
    checked(sqlx::query(statement).execute(pool).await);
}

fn quoted_role(cfg: &Config) -> String {
    // Config accepts only bounded ASCII identifiers; still quote as an identifier.
    format!("\"{}\"", cfg.web_user.replace('"', "\"\""))
}

async fn grant_insert(pool: &PgPool, cfg: &Config, grant: bool) {
    let (verb, direction) = if grant {
        ("GRANT", "TO")
    } else {
        ("REVOKE", "FROM")
    };
    sql(
        pool,
        &format!(
            "{verb} INSERT ({INSERT_COLUMNS}) ON sessions {direction} {}",
            quoted_role(cfg)
        ),
    )
    .await;
}

struct Seed {
    workspace: Uuid,
    other_workspace: Uuid,
    principals: [Uuid; 2],
    links: [Uuid; 2],
    channels: [Uuid; 2],
    messages: [Uuid; 2],
}

async fn seed(pool: &PgPool) -> Seed {
    let seed = Seed {
        workspace: Uuid::new_v4(),
        other_workspace: Uuid::new_v4(),
        principals: [Uuid::new_v4(), Uuid::new_v4()],
        links: [Uuid::new_v4(), Uuid::new_v4()],
        channels: [Uuid::new_v4(), Uuid::new_v4()],
        messages: [Uuid::new_v4(), Uuid::new_v4()],
    };
    for (workspace, team) in [
        (seed.workspace, "TSYNTHETIC"),
        (seed.other_workspace, "TOTHER"),
    ] {
        checked(
            sqlx::query("INSERT INTO workspaces (id,slack_team_id,display_name) VALUES ($1,$2,$2)")
                .bind(workspace)
                .bind(team)
                .execute(pool)
                .await,
        );
    }
    for principal in seed.principals {
        checked(
            sqlx::query("INSERT INTO principals (id,display_name) VALUES ($1,'Synthetic person')")
                .bind(principal)
                .execute(pool)
                .await,
        );
    }
    // Principal A also has a genuinely authorized other-workspace channel. The
    // TSYNTHETIC cookie must still never authorize it or advertise it in /me.
    for (workspace, team, user, principal, link, channel, message, source_channel) in [
        (
            seed.workspace,
            "TSYNTHETIC",
            "UALPHA",
            seed.principals[0],
            seed.links[0],
            seed.channels[0],
            seed.messages[0],
            "CALPHA",
        ),
        (
            seed.workspace,
            "TSYNTHETIC",
            "UBETA",
            seed.principals[1],
            seed.links[1],
            seed.channels[1],
            seed.messages[1],
            "CBETA",
        ),
        (
            seed.other_workspace,
            "TOTHER",
            "UALPHA",
            seed.principals[0],
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            "COTHER",
        ),
    ] {
        checked(
            sqlx::query("INSERT INTO slack_users (workspace_id,slack_user_id,display_name) VALUES ($1,$2,$3)")
                .bind(workspace)
                .bind(user)
                .bind(format!("Slack {team} {user}"))
                .execute(pool)
                .await,
        );
        checked(sqlx::query("INSERT INTO slack_identity_links (id,principal_id,workspace_id,slack_user_id,verified_at) VALUES ($1,$2,$3,$4,now())")
            .bind(link).bind(principal).bind(workspace).bind(user).execute(pool).await);
        checked(sqlx::query("INSERT INTO channels (id,workspace_id,slack_channel_id,name,kind) VALUES ($1,$2,$3,$3,'public')")
            .bind(channel).bind(workspace).bind(source_channel).execute(pool).await);
        checked(sqlx::query("INSERT INTO collection_targets (workspace_id,channel_id,enabled,checked_at) VALUES ($1,$2,true,now())")
            .bind(workspace).bind(channel).execute(pool).await);
        checked(sqlx::query("INSERT INTO memberships (workspace_id,channel_id,slack_user_id,state,checked_at,fresh_until) VALUES ($1,$2,$3,'active',now(),now()+interval '1 hour')")
            .bind(workspace).bind(channel).bind(user).execute(pool).await);
        checked(sqlx::query("INSERT INTO messages (id,workspace_id,channel_id,source_team_id,source_channel_id,source_ts,source_ts_micros,author_slack_user_id,body_text,content_version,source_version_micros,content_hash,created_at) VALUES ($1,$2,$3,$4,$5,'1700000000.000001',1700000000000001,$6,'synthetic shared needle','1700000000.000001',1700000000000001,$7,now())")
            .bind(message).bind(workspace).bind(channel).bind(team).bind(source_channel)
            .bind(user).bind(vec![42_u8; 32]).execute(pool).await);
    }
    let manager = PgBrowserSessions::new(pool.clone());
    for link in seed.links {
        checked(manager.set_login_enabled(link, true).await);
    }
    seed
}

struct Transport {
    token: Mutex<Option<Vec<u8>>>,
    keys: Vec<u8>,
}

#[async_trait]
impl OidcHttpTransport for Transport {
    async fn execute(&self, request: HttpRequest) -> Result<HttpResponse, AuthError> {
        let bytes = if request.method() == http::Method::POST && request.uri() == SLACK_TOKEN_URL {
            let redirect = format!("{PUBLIC}{CALLBACK_PATH}");
            let expected = form(&[
                ("grant_type", "authorization_code"),
                ("code", CODE),
                ("client_id", CLIENT),
                ("client_secret", SECRET),
                ("redirect_uri", &redirect),
            ]);
            assert!(
                request.body().as_slice() == expected.as_bytes(),
                "unexpected exchange form"
            );
            checked(self.token.lock())
                .take()
                .expect("synthetic token response missing")
        } else if request.method() == http::Method::GET && request.uri() == SLACK_JWKS_URL {
            self.keys.clone()
        } else {
            panic!("unexpected synthetic OIDC endpoint");
        };
        Ok(checked(
            http::Response::builder()
                .status(200)
                .header(header::CONTENT_TYPE, "application/json")
                .body(bytes),
        ))
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Claims {
    #[serde(rename = "https://slack.com/team_id")]
    team: String,
    #[serde(rename = "https://slack.com/user_id")]
    user: String,
}
impl AdditionalClaims for Claims {}
type SignedToken =
    IdToken<Claims, CoreGenderClaim, CoreJweContentEncryptionAlgorithm, CoreJwsSigningAlgorithm>;

struct Browser {
    app: Router,
    service: Arc<LoginService>,
    transport: Arc<Transport>,
    key: CoreRsaPrivateSigningKey,
}

impl Browser {
    async fn new(pool: &PgPool) -> Self {
        let private = checked(rsa::RsaPrivateKey::new(&mut rand_08::rngs::OsRng, 2048));
        let pem = checked(private.to_pkcs1_pem(LineEnding::LF));
        let key = checked(CoreRsaPrivateSigningKey::from_pem(
            &pem,
            Some(JsonWebKeyId::new("synthetic-m2-key".into())),
        ));
        let transport = Arc::new(Transport {
            token: Mutex::new(None),
            keys: checked(serde_json::to_vec(&CoreJsonWebKeySet::new(vec![
                key.as_verification_key(),
            ]))),
        });
        let provider = checked(SlackOidcProvider::with_transport(
            checked(SlackOidcCredentials::new(CLIENT.into(), SECRET.into())),
            &format!("{PUBLIC}{CALLBACK_PATH}"),
            transport.clone(),
        ));
        let service = Arc::new(checked(LoginService::new(
            Arc::new(provider),
            LoginConfig {
                allowed_identities: [
                    ("TSYNTHETIC".into(), "UALPHA".into()),
                    ("TSYNTHETIC".into(), "UBETA".into()),
                    ("TSYNTHETIC".into(), "UUNMAPPED".into()),
                ]
                .into(),
                ..LoginConfig::default()
            },
        )));
        let app = checked(
            slacklogger::browser_entry::router(
                checked(PgStore::new(pool.clone(), vec![17; 32])),
                service.clone(),
                PUBLIC,
            )
            .await,
        );
        Self {
            app,
            service,
            transport,
            key,
        }
    }

    async fn verified(&self, user: &str) -> String {
        let response = send(&self.app, request("POST", "/auth/slack/start", "", ""), 303).await;
        let browser = cookie(&response, web::BROWSER_COOKIE);
        let mut url = checked(Url::parse(checked(
            response.headers()[header::LOCATION].to_str(),
        )));
        let query: BTreeMap<_, _> = url.query_pairs().into_owned().collect();
        assert!(
            query.get("client_id").is_some_and(|v| v == CLIENT)
                && query.get("response_mode").is_some_and(|v| v == "form_post")
                && query
                    .get("redirect_uri")
                    .is_some_and(|v| v == &format!("{PUBLIC}{CALLBACK_PATH}")),
            "unexpected authorization parameters"
        );
        url.set_query(None);
        assert!(
            url.as_str() == SLACK_AUTHORIZE_URL,
            "unexpected authorization endpoint"
        );
        let state = query.get("state").expect("state missing");
        let nonce = query.get("nonce").expect("nonce missing");
        let now = chrono::Utc::now().timestamp();
        let claims: IdTokenClaims<Claims, CoreGenderClaim> = checked(serde_json::from_value(
            json!({
                "iss": SLACK_ISSUER, "aud": CLIENT, "sub": user, "exp": now + 300, "iat": now,
                "nonce": nonce, "https://slack.com/team_id": "TSYNTHETIC", "https://slack.com/user_id": user
            }),
        ));
        let jwt = checked(SignedToken::new(
            claims,
            &self.key,
            CoreJwsSigningAlgorithm::RsaSsaPkcs1V15Sha256,
            Some(&AccessToken::new(ACCESS.into())),
            None,
        ))
        .to_string();
        *checked(self.transport.token.lock()) = Some(checked(serde_json::to_vec(&json!({
            "id_token": jwt, "access_token": ACCESS, "token_type": "Bearer"
        }))));
        let callback_form = form(&[("state", state), ("code", CODE)]);
        // Exercise both provider return formats through signed OIDC, durable
        // session admission, isolation and revocation. Top-level GET navigation
        // may omit Origin; it must still use the original browser at completion.
        let callback_request = if user == "UALPHA" {
            let uri = format!("{CALLBACK_PATH}?{callback_form}");
            send(
                &self.app,
                checked(
                    Request::builder()
                        .method("HEAD")
                        .uri(&uri)
                        .body(Body::empty()),
                ),
                405,
            )
            .await;
            checked(
                Request::builder()
                    .method("GET")
                    .uri(uri)
                    .header("sec-fetch-site", "cross-site")
                    .body(Body::empty()),
            )
        } else {
            request("POST", CALLBACK_PATH, "", &callback_form)
        };
        let callback = send(&self.app, callback_request, 303).await;
        assert!(
            callback.headers()[header::LOCATION] == "/auth/slack/finish",
            "callback did not clear its query from the redirect"
        );
        assert!(
            callback
                .headers()
                .get_all(header::SET_COOKIE)
                .iter()
                .count()
                == 1,
            "callback issued unexpected cookies"
        );
        format!("{browser}; {}", cookie(&callback, web::STATE_COOKIE))
    }

    async fn login(&self, user: &str) -> String {
        let proof = self.verified(user).await;
        let response = send(
            &self.app,
            request("POST", "/auth/slack/complete", &proof, ""),
            204,
        )
        .await;
        let session = cookie(&response, web::SESSION_COOKIE);
        assert!(
            checked(to_bytes(response.into_body(), 4096).await).is_empty(),
            "completion body not empty"
        );
        let replay = send(
            &self.app,
            request("POST", "/auth/slack/complete", &proof, ""),
            400,
        )
        .await;
        assert!(
            !replay.headers().contains_key(header::SET_COOKIE),
            "replay issued cookie"
        );
        session
    }

    async fn refuse_login(&self, user: &str) {
        // A real signed callback must succeed first: the rejection being tested
        // is durable admission, not the LoginService configuration allowlist.
        let proof = self.verified(user).await;
        for _ in 0..2 {
            let denied = send(
                &self.app,
                request("POST", "/auth/slack/complete", &proof, ""),
                400,
            )
            .await;
            assert!(
                !denied.headers().contains_key(header::SET_COOKIE),
                "refused admission or its replay issued a cookie"
            );
        }
    }
}

fn form(pairs: &[(&str, &str)]) -> String {
    form_urlencoded::Serializer::new(String::new())
        .extend_pairs(pairs.iter().copied())
        .finish()
}

fn request(method: &str, path: &str, cookies: &str, body: &str) -> Request {
    let callback = path == CALLBACK_PATH;
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header(header::ORIGIN, if callback { SLACK_ISSUER } else { PUBLIC })
        .header(
            "sec-fetch-site",
            if callback {
                "cross-site"
            } else {
                "same-origin"
            },
        );
    if !cookies.is_empty() {
        builder = builder.header(header::COOKIE, cookies);
    }
    if method == "POST" {
        builder = builder.header(
            header::CONTENT_TYPE,
            if callback {
                "application/x-www-form-urlencoded"
            } else {
                "application/json"
            },
        );
    }
    checked(builder.body(Body::from(body.to_owned())))
}

fn cookie(response: &Response, name: &str) -> String {
    let prefix = format!("{name}=");
    let raw = response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|v| checked(v.to_str()))
        .find(|v| v.starts_with(&prefix))
        .expect("expected cookie missing");
    assert!(
        raw.contains("; Secure; HttpOnly; Path=/; SameSite=Lax;"),
        "unsafe cookie flags"
    );
    raw.split(';')
        .next()
        .expect("cookie pair missing")
        .to_owned()
}

async fn send(app: &Router, request: Request, status: u16) -> Response {
    let route = match request.uri().path() {
        "/auth/slack/start" => "start",
        "/auth/slack/callback" => "callback",
        "/auth/slack/complete" => "complete",
        "/auth/slack/logout" => "logout",
        "/api/v1/me" => "me",
        "/api/v1/me/avatar" => "account_avatar",
        path if path.ends_with("/avatar") => "message_avatar",
        path if path.starts_with("/api/") => "archive",
        _ => "public",
    };
    let response = checked(checked(
        tokio::time::timeout(Duration::from_secs(20), app.clone().oneshot(request)).await,
    ));
    if response.status().as_u16() != status {
        eprintln!(
            "fixture_http_failure route={route} expected={status} actual={}",
            response.status().as_u16()
        );
    }
    assert_eq!(
        response.status().as_u16(),
        status,
        "unexpected acceptance HTTP status"
    );
    assert!(
        response
            .headers()
            .get(header::CACHE_CONTROL)
            .is_some_and(|v| v == "no-store"),
        "missing no-store boundary"
    );
    response
}

async fn api(
    app: &Router,
    method: &str,
    path: &str,
    cookie: &str,
    body: &str,
    status: u16,
) -> Value {
    let response = send(app, request(method, path, cookie, body), status).await;
    checked(serde_json::from_slice(&checked(
        to_bytes(response.into_body(), 65536).await,
    )))
}

fn only_id(value: &Value, expected: Uuid) {
    let items = value["items"].as_array().expect("items missing");
    assert!(
        items.len() == 1 && items[0]["id"] == expected.to_string(),
        "scope mismatch"
    );
}

async fn isolation(app: &Router, seed: &Seed, cookies: &[String; 2]) {
    let base = format!("/api/v1/workspaces/{}", seed.workspace);
    for (i, cookie) in cookies.iter().enumerate() {
        let me = api(app, "GET", "/api/v1/me", cookie, "", 200).await;
        assert!(
            me["id"] == seed.principals[i].to_string(),
            "wrong principal"
        );
        let user = ["UALPHA", "UBETA"][i];
        assert!(
            me["slack_account"]
                == json!({
                    "workspace_id": seed.workspace,
                    "team_id": "TSYNTHETIC",
                    "user_id": user,
                    "display_name": format!("Slack TSYNTHETIC {user}"),
                    "workspace_name": "TSYNTHETIC",
                    "avatar_available": false,
                }),
            "account details did not match the verified Slack identity"
        );
        let workspaces = me["workspaces"].as_array().expect("workspaces missing");
        assert!(
            workspaces.len() == 1 && workspaces[0]["id"] == seed.workspace.to_string(),
            "workspace leak"
        );
        only_id(
            &api(app, "GET", &format!("{base}/channels"), cookie, "", 200).await,
            seed.channels[i],
        );
        only_id(
            &api(
                app,
                "GET",
                &format!("{base}/channels/{}/messages", seed.channels[i]),
                cookie,
                "",
                200,
            )
            .await,
            seed.messages[i],
        );
        let message = api(
            app,
            "GET",
            &format!("{base}/messages/{}", seed.messages[i]),
            cookie,
            "",
            200,
        )
        .await;
        assert!(
            message["id"] == seed.messages[i].to_string(),
            "wrong message"
        );
        let thread = api(
            app,
            "GET",
            &format!("{base}/messages/{}/thread", seed.messages[i]),
            cookie,
            "",
            200,
        )
        .await;
        assert!(
            thread["parent"]["id"] == seed.messages[i].to_string()
                && thread["replies"]["items"]
                    .as_array()
                    .is_some_and(Vec::is_empty),
            "wrong thread"
        );
        let search = api(
            app,
            "POST",
            &format!("{base}/search"),
            cookie,
            r#"{"query":"synthetic shared needle","mode":"literal"}"#,
            200,
        )
        .await;
        let hits = search["items"].as_array().expect("search items missing");
        assert!(
            hits.len() == 1 && hits[0]["message"]["id"] == seed.messages[i].to_string(),
            "search scope leak"
        );
        let status = api(app, "GET", &format!("{base}/status"), cookie, "", 200).await;
        assert!(
            status["channel_count"] == 1 && status["message_count"] == 1,
            "status scope leak"
        );
        for id in [seed.channels[1 - i], Uuid::new_v4()] {
            // Existing collection API returns the same empty page for an
            // inaccessible channel and a nonexistent one; no identifiers leak.
            let hidden = api(
                app,
                "GET",
                &format!("{base}/channels/{id}/messages"),
                cookie,
                "",
                200,
            )
            .await;
            assert!(
                hidden["items"].as_array().is_some_and(Vec::is_empty)
                    && hidden["next_cursor"].is_null(),
                "inaccessible collection leaked data"
            );
        }
        for id in [seed.messages[1 - i], Uuid::new_v4()] {
            for suffix in ["", "/thread", "/avatar"] {
                api(
                    app,
                    "GET",
                    &format!("{base}/messages/{id}{suffix}"),
                    cookie,
                    "",
                    404,
                )
                .await;
            }
        }
        for suffix in ["channels", "status"] {
            api(
                app,
                "GET",
                &format!("/api/v1/workspaces/{}/{suffix}", seed.other_workspace),
                cookie,
                "",
                404,
            )
            .await;
        }
    }
}

const SYNTHETIC_AVATAR: &[u8] = b"GIF89a\x01\x00\x01\x00\x80\x00\x00\x00\x00\x00\xff\xff\xff\x21\xf9\x04\x01\x00\x00\x00\x00\x2c\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x01\x44\x00\x3b";

fn avatar_path(seed: &Seed, index: usize) -> String {
    format!(
        "/api/v1/workspaces/{}/messages/{}/avatar",
        seed.workspace, seed.messages[index]
    )
}

async fn assert_avatar(app: &Router, seed: &Seed, cookie: &str, index: usize, expected: &[u8]) {
    assert_image(app, &avatar_path(seed, index), cookie, expected).await;
}

async fn assert_image(app: &Router, path: &str, cookie: &str, expected: &[u8]) {
    let response = send(app, request("GET", path, cookie, ""), 200).await;
    assert!(response.headers()[header::CONTENT_TYPE] == "image/gif");
    assert!(response.headers()["x-content-type-options"] == "nosniff");
    assert!(response.headers()["cross-origin-resource-policy"] == "same-origin");
    let bytes = checked(to_bytes(response.into_body(), 262144).await);
    assert!(bytes.as_ref() == expected, "cached image bytes changed");
}

/// The icon is a private file named by workspace UUID. Only a signed-in member
/// of that workspace gets it, even when another workspace has a file too.
async fn workspace_icon_acceptance(app: &Router, seed: &Seed, cookies: &[String; 2]) {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    let directory = checked(std::fs::canonicalize(std::env::temp_dir()))
        .join(format!("slacklogger-icon-{}", Uuid::new_v4()));
    checked(std::fs::DirBuilder::new().mode(0o700).create(&directory));
    let path = format!("/api/v1/workspaces/{}/icon", seed.workspace);
    api(app, "GET", &path, &cookies[0], "", 404).await; // Not configured.
    let app = app.clone().layer(axum::Extension(
        slacklogger::workspace_icon::WorkspaceIcons::new(directory.clone()),
    ));
    api(&app, "GET", &path, &cookies[0], "", 404).await; // No file.
    for workspace in [seed.workspace, seed.other_workspace] {
        let file = directory.join(workspace.to_string());
        checked(std::fs::write(&file, SYNTHETIC_AVATAR));
        checked(std::fs::set_permissions(
            &file,
            std::fs::Permissions::from_mode(0o600),
        ));
    }
    for cookie in cookies {
        assert_image(&app, &path, cookie, SYNTHETIC_AVATAR).await;
    }
    for workspace in [seed.other_workspace, Uuid::new_v4()] {
        let hidden = format!("/api/v1/workspaces/{workspace}/icon");
        api(&app, "GET", &hidden, &cookies[0], "", 404).await;
    }
    api(&app, "GET", &path, "", "", 401).await;
    api(&app, "GET", &format!("{path}?v=1"), &cookies[0], "", 400).await;
    checked(std::fs::remove_dir_all(&directory));
}

/// The list and the images come from private files beside the Web settings.
/// Only a signed-in member of that workspace reads them.
async fn custom_emoji_acceptance(app: &Router, seed: &Seed, cookies: &[String; 2]) {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    let directory = checked(std::fs::canonicalize(std::env::temp_dir()))
        .join(format!("slacklogger-emoji-{}", Uuid::new_v4()));
    checked(std::fs::DirBuilder::new().mode(0o700).create(&directory));
    let id = "a".repeat(64);
    let list = format!("/api/v1/workspaces/{}/emoji", seed.workspace);
    let image = format!("{list}/{id}");
    api(app, "GET", &list, &cookies[0], "", 404).await; // Not configured.
    let app = app.clone().layer(axum::Extension(
        slacklogger::custom_emoji::CustomEmoji::new(directory.clone()),
    ));
    let empty = api(&app, "GET", &list, &cookies[0], "", 200).await;
    assert!(empty == serde_json::json!({ "images": {}, "aliases": {} }));
    let index = serde_json::json!({ "version": 1, "images": { "合成_絵": id }, "aliases": { "synthetic_yes": "+1" } });
    for workspace in [seed.workspace, seed.other_workspace] {
        let files = directory.join(workspace.to_string());
        checked(std::fs::DirBuilder::new().mode(0o700).create(&files));
        for (name, bytes) in [
            ("index.json", index.to_string().into_bytes()),
            (id.as_str(), SYNTHETIC_AVATAR.to_vec()),
        ] {
            checked(std::fs::write(files.join(name), bytes));
            checked(std::fs::set_permissions(
                files.join(name),
                std::fs::Permissions::from_mode(0o600),
            ));
        }
    }
    for cookie in cookies {
        let seen = api(&app, "GET", &list, cookie, "", 200).await;
        assert!(
            seen["images"]["合成_絵"] == id.as_str() && seen["aliases"]["synthetic_yes"] == "+1"
        );
        assert_image(&app, &image, cookie, SYNTHETIC_AVATAR).await;
    }
    for workspace in [seed.other_workspace, Uuid::new_v4()] {
        let hidden = format!("/api/v1/workspaces/{workspace}/emoji");
        api(&app, "GET", &hidden, &cookies[0], "", 404).await;
        api(&app, "GET", &format!("{hidden}/{id}"), &cookies[0], "", 404).await;
    }
    for path in [&list, &image] {
        api(&app, "GET", path, "", "", 401).await;
        api(&app, "GET", &format!("{path}?v=1"), &cookies[0], "", 400).await;
    }
    for name in ["index.json".to_owned(), "b".repeat(64), "%2E%2E".to_owned()] {
        api(&app, "GET", &format!("{list}/{name}"), &cookies[0], "", 404).await;
    }
    checked(std::fs::remove_dir_all(&directory));
}

/// Everything an answer says, apart from the ID of the request.
async fn answer(app: &Router, method: &str, path: &str, cookie: &str) -> (u16, Vec<String>, Value) {
    let response = checked(checked(
        tokio::time::timeout(
            Duration::from_secs(20),
            app.clone().oneshot(request(method, path, cookie, "")),
        )
        .await,
    ));
    let status = response.status().as_u16();
    let mut headers: Vec<String> = response
        .headers()
        .iter()
        .filter(|(name, _)| name.as_str() != "x-request-id")
        .map(|(name, value)| format!("{name}: {}", value.to_str().unwrap_or("?")))
        .collect();
    headers.sort();
    let bytes = checked(to_bytes(response.into_body(), 65536).await);
    let mut body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    if let Some(error) = body.get_mut("error").and_then(Value::as_object_mut) {
        error.remove("request_id");
    }
    (status, headers, body)
}

/// Only a listed viewer is told about the statistics. For everyone else the
/// routes answer like a route that does not exist.
async fn mention_viewers_acceptance(
    owner: &PgPool,
    app: &Router,
    seed: &Seed,
    cookies: &[String; 2],
) {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    let directory = checked(std::fs::canonicalize(std::env::temp_dir()))
        .join(format!("slacklogger-viewers-{}", Uuid::new_v4()));
    checked(std::fs::DirBuilder::new().mode(0o700).create(&directory));
    let file = directory.join("mention-viewers.txt");
    let list = |content: &str, mode: u32| {
        checked(std::fs::write(&file, content));
        checked(std::fs::set_permissions(
            &file,
            std::fs::Permissions::from_mode(mode),
        ));
    };
    let configured = app.clone().layer(axum::Extension(
        slacklogger::mention_viewers::MentionViewers::new(file.clone()),
    ));

    let workspace = format!("/api/v1/workspaces/{}", seed.workspace);
    let query = "from=2023-11-14T00%3A00%3A00.000000Z&to=2023-11-21T00%3A00%3A00.000000Z";
    let routes = [
        format!("{workspace}/mentions?{query}"),
        format!("{workspace}/mentions/UMENTIONED1?{query}"),
        format!("{workspace}/mentions"),
        format!("{workspace}/mentions/not-a-user?{query}"),
        format!("/api/v1/workspaces/not-a-uuid/mentions?{query}"),
        format!("/api/v1/workspaces/{}/mentions?{query}", Uuid::new_v4()),
    ];
    let unknown = format!("{workspace}/no-such-route?{query}");
    let hidden = async |app: &Router, cookie: &str| {
        for method in ["GET", "HEAD", "PUT", "DELETE", "OPTIONS"] {
            let expected = answer(app, method, &unknown, cookie).await;
            for route in &routes {
                assert!(
                    answer(app, method, route, cookie).await == expected,
                    "differs from an unknown route"
                );
            }
        }
        assert!(answer(app, "GET", &routes[0], cookie).await.0 == 404);
        let me = api(app, "GET", "/api/v1/me", cookie, "", 200).await;
        assert!(me.get("mention_stats").is_none(), "viewer flag shown");
    };
    let shown = async |app: &Router, cookie: &str| {
        let me = api(app, "GET", "/api/v1/me", cookie, "", 200).await;
        assert!(me["mention_stats"] == true, "viewer flag missing");
        api(app, "GET", &routes[0], cookie, "", 200).await;
    };

    // Not configured, and configured without a file.
    for app in [app, &configured] {
        for cookie in cookies {
            hidden(app, cookie).await;
        }
    }
    list("# synthetic\nUALPHA\n", 0o600);
    shown(&configured, &cookies[0]).await;
    hidden(&configured, &cookies[1]).await;
    for method in ["POST", "PUT", "DELETE"] {
        assert!(
            answer(&configured, method, &routes[0], &cookies[0]).await
                == answer(&configured, method, &unknown, &cookies[0]).await,
            "only reads"
        );
    }
    // The change applies to the next request, in both directions.
    list("UBETA\n", 0o600);
    shown(&configured, &cookies[1]).await;
    hidden(&configured, &cookies[0]).await;
    // A shared file or a bad line turns it off for everyone.
    for (content, mode) in [
        ("UALPHA\nUBETA\n", 0o640),
        ("UALPHA\nUBETA\nbad line\n", 0o600),
    ] {
        list(content, mode);
        for cookie in cookies {
            hidden(&configured, cookie).await;
        }
        list(content, 0o600);
    }
    api(&configured, "GET", &routes[0], "", "", 401).await;

    list("UALPHA\nUBETA\n", 0o600);
    mention_acceptance(owner, &configured, seed, cookies).await;
    checked(std::fs::remove_dir_all(&directory));
}

/// The statistics run with the web role's grants.  A viewer who is not in a
/// channel gets its name and counts, never an ID that opens it or its text.
async fn mention_acceptance(owner: &PgPool, app: &Router, seed: &Seed, cookies: &[String; 2]) {
    const TARGET: &str = "UMENTIONED1";
    let message = Uuid::new_v4();
    checked(
        sqlx::query("INSERT INTO slack_users (workspace_id,slack_user_id,display_name) VALUES ($1,$2,'Synthetic mentioned')")
            .bind(seed.workspace)
            .bind(TARGET)
            .execute(owner)
            .await,
    );
    // Posted in the second person's channel, which the first is not in.
    checked(
        sqlx::query("INSERT INTO messages (id,workspace_id,channel_id,source_team_id,source_channel_id,source_ts,source_ts_micros,author_slack_user_id,body_text,content_version,source_version_micros,content_hash,created_at) VALUES ($1,$2,$3,'TSYNTHETIC','CBETA','1700000100.000001',1700000100000001,'UBETA','<@UMENTIONED1> unjoined wording','1700000100.000001',1700000100000001,$4,now())")
            .bind(message)
            .bind(seed.workspace)
            .bind(seed.channels[1])
            .bind(vec![43_u8; 32])
            .execute(owner)
            .await,
    );
    let query = "from=2023-11-14T00%3A00%3A00.000000Z&to=2023-11-21T00%3A00%3A00.000000Z";
    let base = format!("/api/v1/workspaces/{}/mentions", seed.workspace);
    for (index, member) in [(0, false), (1, true)] {
        let overview = api(
            app,
            "GET",
            &format!("{base}?{query}"),
            &cookies[index],
            "",
            200,
        )
        .await;
        assert!(overview["me"] == ["UALPHA", "UBETA"][index], "viewer");
        assert!(overview["totals"]["received"] == 1, "mention total");
        let rows = overview["people"].as_array().expect("people missing");
        assert!(
            rows.len() == 2 && rows[0]["user_id"] == TARGET && rows[0]["unreplied"] == 1,
            "overview rows"
        );
        let detail = api(
            app,
            "GET",
            &format!("{base}/{TARGET}?{query}"),
            &cookies[index],
            "",
            200,
        )
        .await;
        let waiting = &detail["unreplied"][0];
        assert!(
            waiting["member"] == member && waiting["channel_name"] == "CBETA",
            "channel row"
        );
        assert!(
            waiting.get("message_id").is_some() == member
                && waiting.get("channel_id").is_some() == member,
            "only a member gets the link"
        );
        let wire = format!("{overview}{detail}");
        assert!(!wire.contains("unjoined wording"), "message text escaped");
        assert!(
            wire.contains(&message.to_string()) == member,
            "message id scope"
        );
    }
    for workspace in [seed.other_workspace, Uuid::new_v4()] {
        let hidden = format!("/api/v1/workspaces/{workspace}/mentions");
        api(
            app,
            "GET",
            &format!("{hidden}?{query}"),
            &cookies[0],
            "",
            404,
        )
        .await;
        api(
            app,
            "GET",
            &format!("{hidden}/{TARGET}?{query}"),
            &cookies[0],
            "",
            404,
        )
        .await;
    }
    api(app, "GET", &format!("{base}?{query}"), "", "", 401).await;
    api(app, "GET", &format!("{base}/{TARGET}?{query}"), "", "", 401).await;
    for bad in [
        base.clone(),
        format!("{base}?{query}&extra=1"),
        format!("{base}?from=2023-11-21T00%3A00%3A00.000000Z&to=2023-11-14T00%3A00%3A00.000000Z"),
        format!("{base}?from=2023-11-14&to=2023-11-21"),
        format!("{base}/not-a-user?{query}"),
    ] {
        api(app, "GET", &bad, &cookies[0], "", 400).await;
    }
    checked(
        sqlx::query("DELETE FROM messages WHERE id=$1")
            .bind(message)
            .execute(owner)
            .await,
    );
    checked(
        sqlx::query("DELETE FROM slack_users WHERE workspace_id=$1 AND slack_user_id=$2")
            .bind(seed.workspace)
            .bind(TARGET)
            .execute(owner)
            .await,
    );
}

async fn avatar_acceptance(
    owner: &PgPool,
    web_pool: &PgPool,
    cfg: &Config,
    app: &Router,
    seed: &Seed,
    cookies: &[String; 2],
) {
    const WRITER: &str = "slacklogger_avatar_fixture";
    sql(owner, "CREATE ROLE slacklogger_avatar_fixture LOGIN NOINHERIT NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION NOBYPASSRLS").await;
    sql(
        owner,
        "GRANT USAGE ON SCHEMA public TO slacklogger_avatar_fixture",
    )
    .await;
    for grant in [
        "GRANT SELECT (id,slack_team_id,state) ON workspaces TO slacklogger_avatar_fixture",
        "GRANT SELECT (workspace_id,id,slack_channel_id,collected,kind) ON channels TO slacklogger_avatar_fixture",
        "GRANT SELECT (workspace_id,channel_id,enabled) ON collection_targets TO slacklogger_avatar_fixture",
        "GRANT SELECT (workspace_id,slack_user_id,avatar_bytes,avatar_fetched_at,deleted,bot_id,avatar_retry_after) ON slack_users TO slacklogger_avatar_fixture",
        "GRANT SELECT (workspace_id,channel_id,author_slack_user_id,state,source_team_id,source_channel_id,source_ts,created_at) ON messages TO slacklogger_avatar_fixture",
        "GRANT SELECT (workspace_id,channel_id,source_ts) ON deletion_tombstones TO slacklogger_avatar_fixture",
    ] {
        sql(owner, grant).await;
    }
    sql(owner, "GRANT UPDATE (avatar_content_type,avatar_bytes,avatar_fetched_at,avatar_retry_after) ON slack_users TO slacklogger_avatar_fixture").await;
    let writer = connect(cfg, WRITER).await;
    #[cfg(target_os = "linux")]
    {
        let schemas: Vec<String> = checked(sqlx::query_scalar(
            "SELECT n.nspname::text FROM pg_proc p JOIN pg_namespace n ON n.oid=p.pronamespace
             JOIN pg_depend d ON d.classid='pg_proc'::regclass AND d.objid=p.oid AND d.deptype='e'
                AND d.refclassid='pg_extension'::regclass
             JOIN pg_extension e ON e.oid=d.refobjid
             WHERE e.extname='pg_tde' AND p.proname='pg_tde_is_encrypted'
                AND p.pronargs=1 AND p.proargtypes[0]='regclass'::regtype AND p.prorettype='bool'::regtype",
        ).fetch_all(owner).await);
        assert!(schemas.len() == 1, "TDE inspection function missing");
        sql(owner, &format!("GRANT EXECUTE ON FUNCTION \"{}\".pg_tde_is_encrypted(regclass) TO slacklogger_avatar_fixture", schemas[0].replace('"', "\"\""))).await;
        checked(slacklogger::avatar_runtime::check_database(&writer).await);
        assert!(
            slacklogger::avatar_runtime::check_database(owner)
                .await
                .is_err()
        );
        sql(
            owner,
            "GRANT SELECT ON messages TO slacklogger_avatar_fixture",
        )
        .await;
        assert!(
            slacklogger::avatar_runtime::check_database(&writer)
                .await
                .is_err(),
            "broad message reader admitted as avatar worker"
        );
        sql(
            owner,
            "REVOKE SELECT ON messages FROM slacklogger_avatar_fixture",
        )
        .await;
        // PostgreSQL's table-level REVOKE also removes the column grants.
        sql(owner, "GRANT SELECT (workspace_id,channel_id,author_slack_user_id,state,source_team_id,source_channel_id,source_ts,created_at) ON messages TO slacklogger_avatar_fixture").await;
        checked(slacklogger::avatar_runtime::check_database(&writer).await);
        assert!(
            slacklogger::avatar_runtime::check_database_shared_budget(&writer)
                .await
                .is_err()
        );
        for grant in [
            "GRANT SELECT (workspace_id,source_team_id,method,next_allowed_at,blocked) ON slack_method_budget TO slacklogger_avatar_fixture",
            "GRANT INSERT (workspace_id,source_team_id,method,next_allowed_at) ON slack_method_budget TO slacklogger_avatar_fixture",
            "GRANT UPDATE (next_allowed_at,blocked) ON slack_method_budget TO slacklogger_avatar_fixture",
        ] {
            sql(owner, grant).await;
        }
        checked(slacklogger::avatar_runtime::check_database_shared_budget(&writer).await);
        assert!(
            slacklogger::avatar_runtime::check_database(&writer)
                .await
                .is_err()
        );
        sql(
            owner,
            "REVOKE UPDATE (blocked) ON slack_method_budget FROM slacklogger_avatar_fixture",
        )
        .await;
        assert!(
            slacklogger::avatar_runtime::check_database_shared_budget(&writer)
                .await
                .is_err()
        );
        sql(
            owner,
            "GRANT UPDATE (blocked) ON slack_method_budget TO slacklogger_avatar_fixture",
        )
        .await;
        for (grant, revoke) in [
            (
                "GRANT UPDATE (workspace_id) ON slack_method_budget TO slacklogger_avatar_fixture",
                "REVOKE UPDATE (workspace_id) ON slack_method_budget FROM slacklogger_avatar_fixture",
            ),
            (
                "GRANT INSERT (blocked) ON slack_method_budget TO slacklogger_avatar_fixture",
                "REVOKE INSERT (blocked) ON slack_method_budget FROM slacklogger_avatar_fixture",
            ),
            (
                "GRANT UPDATE ON slack_method_budget TO slacklogger_avatar_fixture",
                "REVOKE UPDATE ON slack_method_budget FROM slacklogger_avatar_fixture",
            ),
            (
                "GRANT INSERT (workspace_id) ON public_collection_target_admissions TO slacklogger_avatar_fixture",
                "REVOKE INSERT (workspace_id) ON public_collection_target_admissions FROM slacklogger_avatar_fixture",
            ),
            (
                "GRANT UPDATE (ordinary_public) ON public_collection_target_admissions TO slacklogger_avatar_fixture",
                "REVOKE UPDATE (ordinary_public) ON public_collection_target_admissions FROM slacklogger_avatar_fixture",
            ),
        ] {
            sql(owner, grant).await;
            assert!(
                slacklogger::avatar_runtime::check_database_shared_budget(&writer)
                    .await
                    .is_err(),
                "avatar worker accepted additional authority"
            );
            sql(owner, revoke).await;
            sql(owner, "GRANT UPDATE (next_allowed_at,blocked) ON slack_method_budget TO slacklogger_avatar_fixture").await;
            checked(slacklogger::avatar_runtime::check_database_shared_budget(&writer).await);
        }
    }
    assert!(
        sqlx::query("SELECT body_text FROM messages")
            .fetch_optional(&writer)
            .await
            .err()
            .is_some_and(|error| error
                .as_database_error()
                .is_some_and(|db| db.code().is_some_and(|code| code == "42501"))),
        "avatar worker body read was not permission-denied"
    );
    let users =
        checked(candidates(&writer, seed.workspace, seed.channels[0], "TSYNTHETIC", 200).await);
    assert!(
        users == ["UALPHA"],
        "avatar candidates exceeded collected scope"
    );
    assert!(
        checked(candidates(&writer, seed.workspace, seed.channels[0], "TOTHER", 200).await)
            .is_empty()
    );
    send(
        app,
        request("GET", &avatar_path(seed, 0), &cookies[0], ""),
        404,
    )
    .await;
    send(
        app,
        request("GET", "/api/v1/me/avatar", &cookies[0], ""),
        404,
    )
    .await;
    let image = checked(AvatarImage::new("image/gif", SYNTHETIC_AVATAR.to_vec()));
    assert!(checked(
        store_avatar(
            &writer,
            seed.workspace,
            seed.channels[0],
            "TSYNTHETIC",
            "UALPHA",
            &image
        )
        .await
    ));
    assert!(!checked(
        store_avatar(
            &writer,
            seed.workspace,
            seed.channels[1],
            "TSYNTHETIC",
            "UALPHA",
            &image
        )
        .await
    ));
    assert!(
        checked(candidates(&writer, seed.workspace, seed.channels[0], "TSYNTHETIC", 200).await)
            .is_empty()
    );
    let mut second = SYNTHETIC_AVATAR.to_vec();
    second[13] = 255;
    let second = checked(AvatarImage::new("image/gif", second));
    assert!(checked(
        store_avatar(
            &writer,
            seed.workspace,
            seed.channels[1],
            "TSYNTHETIC",
            "UBETA",
            &second
        )
        .await
    ));
    assert_avatar(app, seed, &cookies[0], 0, SYNTHETIC_AVATAR).await;
    assert_avatar(app, seed, &cookies[1], 1, &second.bytes).await;
    assert_image(app, "/api/v1/me/avatar", &cookies[0], SYNTHETIC_AVATAR).await;
    assert_image(app, "/api/v1/me/avatar", &cookies[1], &second.bytes).await;
    for cookie in cookies {
        let me = api(app, "GET", "/api/v1/me", cookie, "", 200).await;
        assert!(me["slack_account"]["avatar_available"] == true);
        for query in [
            "?",
            "?user_id=UBETA",
            "?team_id=TOTHER",
            "?url=https://external.invalid/image",
        ] {
            send(
                app,
                request("GET", &format!("/api/v1/me/avatar{query}"), cookie, ""),
                400,
            )
            .await;
        }
        send(app, request("POST", "/api/v1/me/avatar", cookie, ""), 405).await;
        send(
            app,
            request("GET", "/api/v1/me/avatar/UBETA", cookie, ""),
            404,
        )
        .await;
    }
    send(app, request("GET", "/api/v1/me/avatar", "", ""), 401).await;

    // Corrupt persistent bytes cannot be served as an image or change identity.
    checked(sqlx::query("UPDATE slack_users SET avatar_bytes=$1 WHERE workspace_id=$2 AND slack_user_id='UALPHA'")
        .bind(b"not an image".as_slice()).bind(seed.workspace).execute(owner).await);
    send(
        app,
        request("GET", "/api/v1/me/avatar", &cookies[0], ""),
        503,
    )
    .await;
    checked(sqlx::query("UPDATE slack_users SET avatar_bytes=$1 WHERE workspace_id=$2 AND slack_user_id='UALPHA'")
        .bind(SYNTHETIC_AVATAR).bind(seed.workspace).execute(owner).await);

    // Missing Slack names fall back to the verified IDs, not the principal label.
    checked(sqlx::query("UPDATE slack_users SET display_name=' ' WHERE workspace_id=$1 AND slack_user_id='UALPHA'")
        .bind(seed.workspace).execute(owner).await);
    let me = api(app, "GET", "/api/v1/me", &cookies[0], "", 200).await;
    assert!(me["slack_account"]["display_name"] == "UALPHA");
    checked(sqlx::query("UPDATE slack_users SET display_name='Slack TSYNTHETIC UALPHA' WHERE workspace_id=$1 AND slack_user_id='UALPHA'")
        .bind(seed.workspace).execute(owner).await);
    for (index, cookie) in cookies.iter().enumerate() {
        send(
            app,
            request("GET", &avatar_path(seed, 1 - index), cookie, ""),
            404,
        )
        .await;
        send(
            app,
            request(
                "GET",
                &format!("{}/avatar", avatar_path(seed, index)),
                cookie,
                "",
            ),
            404,
        )
        .await;
        send(
            app,
            request(
                "GET",
                &format!(
                    "{}?url=https://external.invalid/image",
                    avatar_path(seed, index)
                ),
                cookie,
                "",
            ),
            400,
        )
        .await;
    }
    send(app, request("GET", &avatar_path(seed, 0), "", ""), 401).await;
    send(
        app,
        request(
            "GET",
            &format!(
                "/api/v1/workspaces/{}/messages/{}/avatar",
                seed.other_workspace, seed.messages[0]
            ),
            &cookies[0],
            "",
        ),
        404,
    )
    .await;
    assert!(
        sqlx::query("UPDATE slack_users SET avatar_bytes=NULL WHERE workspace_id=$1")
            .bind(seed.workspace)
            .execute(web_pool)
            .await
            .is_err(),
        "web role wrote avatar cache"
    );
    assert!(
        sqlx::query("UPDATE slack_users SET display_name='forbidden' WHERE workspace_id=$1")
            .bind(seed.workspace)
            .execute(&writer)
            .await
            .is_err(),
        "avatar role wrote identity metadata"
    );
    checked(PgBrowserSessions::new(web_pool.clone()).check_role().await);

    // Expired cache remains readable while a future refresh is pending; actual
    // channel membership expiry must still deny those same persisted bytes.
    checked(sqlx::query("UPDATE slack_users SET avatar_fetched_at=clock_timestamp()-interval '2 days' WHERE workspace_id=$1 AND slack_user_id='UALPHA'").bind(seed.workspace).execute(owner).await);
    assert!(
        checked(candidates(&writer, seed.workspace, seed.channels[0], "TSYNTHETIC", 200).await)
            == ["UALPHA"]
    );
    assert_avatar(app, seed, &cookies[0], 0, SYNTHETIC_AVATAR).await;
    checked(sqlx::query("UPDATE memberships SET fresh_until=clock_timestamp()-interval '1 second' WHERE workspace_id=$1 AND channel_id=$2").bind(seed.workspace).bind(seed.channels[0]).execute(owner).await);
    send(
        app,
        request("GET", &avatar_path(seed, 0), &cookies[0], ""),
        404,
    )
    .await;
    checked(sqlx::query("UPDATE memberships SET fresh_until=clock_timestamp()+interval '1 hour' WHERE workspace_id=$1 AND channel_id=$2").bind(seed.workspace).bind(seed.channels[0]).execute(owner).await);
    assert_avatar(app, seed, &cookies[0], 0, SYNTHETIC_AVATAR).await;
    writer.close().await;
}

#[tokio::test]
#[ignore = "requires parent-owned fresh synthetic PostgreSQL fixture; --test-threads=1"]
async fn signed_oidc_postgres_browser_isolation_and_revocation() {
    checked(tokio::time::timeout(Duration::from_secs(180), acceptance()).await);
}

async fn acceptance() {
    let admission = synthetic_postgres::admit();
    let cfg = config(&admission);
    let owner = connect(&cfg, &cfg.owner_user).await;
    let web_pool = connect(&cfg, &cfg.web_user).await;
    // All target/identity/freshness checks precede migration, grants and seed writes.
    admission
        .identity(&owner, &cfg.database, &cfg.owner_user)
        .await;
    admission
        .identity(&web_pool, &cfg.database, &cfg.web_user)
        .await;
    admission.before_migrations(&owner, &cfg.data_dir).await;
    checked(PgStore::migrate(&owner).await);
    admission.after_migrations(&owner, &cfg.owner_user).await;
    let role = quoted_role(&cfg);
    sql(&owner, &format!("GRANT USAGE ON SCHEMA public TO {role}")).await;
    // Migration 0022 grants the app role EXECUTE on the admission predicate and
    // SELECT on its policy switch. The predicate is SECURITY INVOKER, so the
    // fixture role needs the same two grants (and no membership in the app role).
    sql(
        &owner,
        &format!("GRANT EXECUTE ON FUNCTION public.channel_kind_admitted(uuid,text) TO {role}"),
    )
    .await;
    sql(
        &owner,
        &format!("GRANT SELECT ON public.private_channel_policies TO {role}"),
    )
    .await;
    sql(&owner, &format!("GRANT SELECT ON principals,workspaces,slack_users,slack_identity_links,browser_login_policies,sessions,channels,collection_targets,memberships,messages,files,file_objects,message_files,message_unresolved_files,message_reactions,jobs,embedding_models,embeddings,ingest_checkpoints,workspace_directory_state,workspace_directory_accounts TO {role}")).await;
    sql(&owner, &format!("GRANT SELECT (workspace_id,slack_user_id,display_name,deleted,is_bot) ON legacy_user_profiles TO {role}")).await;
    grant_insert(&owner, &cfg, true).await;
    sql(
        &owner,
        &format!("GRANT UPDATE (revoked_at) ON sessions TO {role}"),
    )
    .await;
    let manager = PgBrowserSessions::new(owner.clone());
    assert!(
        matches!(manager.check_role().await, Err(AuthError::Configuration)),
        "owner role rejection was not an admission decision"
    );
    checked(PgBrowserSessions::new(web_pool.clone()).check_role().await);
    let seed = seed(&owner).await;
    let browser = Browser::new(&web_pool).await;
    // M2B: the admitted entrypoint also serves the public Welcome shell. All
    // private data still comes through the same cookie-authorized DB/API path.
    let shell = send(&browser.app, request("GET", "/", "", ""), 200).await;
    assert!(!shell.headers().contains_key(header::SET_COOKIE));
    assert!(
        shell.headers()["content-security-policy"]
            .to_str()
            .ok()
            .is_some_and(|value| value.contains("script-src 'self'"))
    );
    let shell = checked(to_bytes(shell.into_body(), 65536).await);
    let shell = checked(std::str::from_utf8(&shell));
    assert!(
        shell.contains("id=\"welcomeView\"") && shell.contains("id=\"archiveView\""),
        "browser shell missing application views"
    );
    for asset in [
        "/app.js",
        "/style.css",
        "/slack-mrkdwn.js",
        "/emoji-data.js",
        "/robots.txt",
    ] {
        let response = send(&browser.app, request("GET", asset, "", ""), 200).await;
        assert!(!response.headers().contains_key(header::SET_COOKIE));
    }
    assert!(
        matches!(
            slacklogger::browser_entry::router(
                checked(PgStore::new(owner.clone(), vec![17; 32])),
                browser.service.clone(),
                PUBLIC
            )
            .await,
            Err(AuthError::Configuration)
        ),
        "owner archive pool admitted by browser composition"
    );
    assert!(
        matches!(
            PgBrowserSessions::new(web_pool.clone())
                .set_login_enabled(seed.links[0], true)
                .await,
            Err(AuthError::Configuration)
        ),
        "browser role changed admission policy"
    );
    browser.refuse_login("UUNMAPPED").await;
    checked(
        sqlx::query("DELETE FROM browser_login_policies WHERE slack_identity_link_id=$1")
            .bind(seed.links[0])
            .execute(&owner)
            .await,
    );
    browser.refuse_login("UALPHA").await; // No policy row means no admission.
    checked(
        sqlx::query("INSERT INTO browser_login_policies (slack_identity_link_id) VALUES ($1)")
            .bind(seed.links[0])
            .execute(&owner)
            .await,
    );
    browser.refuse_login("UALPHA").await; // The schema default is disabled.
    checked(manager.set_login_enabled(seed.links[0], true).await);
    let cookies = [browser.login("UALPHA").await, browser.login("UBETA").await];
    assert!(cookies[0] != cookies[1], "session secrets collided");
    isolation(&browser.app, &seed, &cookies).await;
    avatar_acceptance(&owner, &web_pool, &cfg, &browser.app, &seed, &cookies).await;
    workspace_icon_acceptance(&browser.app, &seed, &cookies).await;
    custom_emoji_acceptance(&browser.app, &seed, &cookies).await;
    mention_viewers_acceptance(&owner, &browser.app, &seed, &cookies).await;
    ai_session_acceptance(&owner, &web_pool, &browser, &seed, &cookies).await;

    // Legacy owner bearer is a valid old-store session, but has no OIDC provenance.
    let legacy = "ab".repeat(32);
    checked(sqlx::query("INSERT INTO sessions (id,principal_id,token_digest,expires_at) VALUES ($1,$2,$3,now()+interval '1 hour')")
        .bind(Uuid::new_v4()).bind(seed.principals[0]).bind(checked(session_digest(&legacy)).as_slice())
        .execute(&owner).await);
    let old_store = checked(PgStore::new(owner.clone(), vec![17; 32]));
    assert!(
        checked(old_store.authenticate(&legacy).await).principal_id == seed.principals[0],
        "legacy setup failed"
    );
    api(
        &browser.app,
        "GET",
        "/api/v1/me",
        &format!("{}={legacy}", web::SESSION_COOKIE),
        "",
        401,
    )
    .await;
    let archive_store = checked(PgStore::new(web_pool.clone(), vec![17; 32]));
    let legacy_auth = checked(archive_store.authenticate(&legacy).await);
    checked(
        archive_store
            .validate_session_digest(&legacy_auth, &checked(session_digest(&legacy)))
            .await,
    );
    let browser_secret = cookies[0].split_once('=').expect("session pair missing").1;
    assert!(
        matches!(
            archive_store.authenticate(browser_secret).await,
            Err(archive_core::ArchiveError::Unauthenticated)
        ),
        "browser secret crossed into legacy authentication"
    );
    assert!(
        matches!(
            archive_store
                .validate_session_digest(&legacy_auth, &checked(session_digest(browser_secret)))
                .await,
            Err(archive_core::ArchiveError::Unauthenticated)
        ),
        "browser digest crossed into legacy revalidation"
    );
    let legacy_router = slacklogger::api::router(archive_store);
    let response = checked(
        legacy_router
            .clone()
            .oneshot(checked(
                Request::builder()
                    .uri("/api/v1/me")
                    .header(header::AUTHORIZATION, format!("Bearer {legacy}"))
                    .body(Body::empty()),
            ))
            .await,
    );
    assert!(response.status().as_u16() == 200);
    let me: Value = checked(serde_json::from_slice(&checked(
        to_bytes(response.into_body(), 65536).await,
    )));
    assert!(
        me.get("slack_account").is_none(),
        "legacy session acquired Slack login identity"
    );
    let response = checked(
        legacy_router
            .clone()
            .oneshot(checked(
                Request::builder()
                    .uri("/api/v1/me/avatar")
                    .header(header::AUTHORIZATION, format!("Bearer {legacy}"))
                    .body(Body::empty()),
            ))
            .await,
    );
    assert!(
        response.status().as_u16() == 404,
        "legacy session acquired browser portrait route"
    );
    send(
        &browser.app,
        request(
            "GET",
            "/api/v1/me/avatar",
            &format!("{}={legacy}", web::SESSION_COOKIE),
            "",
        ),
        401,
    )
    .await;
    for (secret, expected) in [(browser_secret, 401), (legacy.as_str(), 200)] {
        let response = checked(
            legacy_router
                .clone()
                .oneshot(checked(
                    Request::builder()
                        .uri(format!(
                            "/api/v1/workspaces/{}/channels",
                            seed.other_workspace
                        ))
                        .header(header::AUTHORIZATION, format!("Bearer {secret}"))
                        .body(Body::empty()),
                ))
                .await,
        );
        assert_eq!(
            response.status().as_u16(),
            expected,
            "legacy authentication boundary failed"
        );
    }

    // A stale transaction snapshot cannot be used for protected management DML.
    // READ COMMITTED is enforced before any row change, so old policies cannot be missed.
    for isolation in ["REPEATABLE READ", "SERIALIZABLE"] {
        let mut tx = checked(owner.begin().await);
        checked(
            sqlx::query(&format!("SET TRANSACTION ISOLATION LEVEL {isolation}"))
                .execute(&mut *tx)
                .await,
        );
        checked(
            sqlx::query("SELECT count(*) FROM browser_login_policies")
                .fetch_one(&mut *tx)
                .await,
        );
        let denied = sqlx::query("UPDATE principals SET status='disabled' WHERE id=$1")
            .bind(seed.principals[0])
            .execute(&mut *tx)
            .await;
        assert!(
            denied.err().is_some_and(|error| error
                .as_database_error()
                .is_some_and(|db| db.code().is_some_and(|code| code == "P0001"))),
            "unsupported management isolation was not explicitly rejected"
        );
        checked(tx.rollback().await);
        api(&browser.app, "GET", "/api/v1/me", &cookies[0], "", 200).await;
    }

    // Reconstruct both LoginService and router, retaining only DB state + cookies.
    // This deliberately does not claim an actual OS-process restart.
    drop(browser);
    let browser = Browser::new(&web_pool).await;
    for cookie in &cookies {
        api(&browser.app, "GET", "/api/v1/me", cookie, "", 200).await;
    }
    // Rebuilding the HTTP/login components must not discard persisted icons.
    assert_avatar(&browser.app, &seed, &cookies[0], 0, SYNTHETIC_AVATAR).await;
    assert_image(
        &browser.app,
        "/api/v1/me/avatar",
        &cookies[0],
        SYNTHETIC_AVATAR,
    )
    .await;
    send(
        &browser.app,
        request("POST", "/auth/slack/logout", &cookies[0], ""),
        204,
    )
    .await;
    api(&browser.app, "GET", "/api/v1/me", &cookies[0], "", 401).await;
    send(
        &browser.app,
        request("GET", "/api/v1/me/avatar", &cookies[0], ""),
        401,
    )
    .await;
    send(
        &browser.app,
        request("GET", &avatar_path(&seed, 0), &cookies[0], ""),
        401,
    )
    .await;
    api(&browser.app, "GET", "/api/v1/me", &cookies[1], "", 200).await;

    // A verified completion cannot bypass a subsequent administrative disable.
    let pending = browser.verified("UBETA").await;
    checked(manager.set_login_enabled(seed.links[1], false).await);
    api(&browser.app, "GET", "/api/v1/me", &cookies[1], "", 401).await;
    send(
        &browser.app,
        request("GET", "/api/v1/me/avatar", &cookies[1], ""),
        401,
    )
    .await;
    let denied = send(
        &browser.app,
        request("POST", "/auth/slack/complete", &pending, ""),
        400,
    )
    .await;
    assert!(
        !denied.headers().contains_key(header::SET_COOKIE),
        "disabled identity issued cookie"
    );
    checked(manager.set_login_enabled(seed.links[1], true).await);
    api(&browser.app, "GET", "/api/v1/me", &cookies[1], "", 401).await;
    let beta = browser.login("UBETA").await;
    api(&browser.app, "GET", "/api/v1/me", &beta, "", 200).await;

    // The actual channels page emits a cursor when items.len() == limit.
    // Change generation while membership remains active, so this specifically
    // exercises a stale cursor (409), not loss of all workspace access (404).
    let base = format!("/api/v1/workspaces/{}", seed.workspace);
    let page = api(
        &browser.app,
        "GET",
        &format!("{base}/channels?limit=1"),
        &beta,
        "",
        200,
    )
    .await;
    let cursor = page["next_cursor"]
        .as_str()
        .expect("bounded channel cursor missing");
    let continuation = format!(
        "{base}/channels?{}",
        form(&[("limit", "1"), ("cursor", cursor)])
    );
    api(&browser.app, "GET", &continuation, &beta, "", 200).await;
    checked(
        sqlx::query("UPDATE memberships SET generation=generation+1 WHERE channel_id=$1")
            .bind(seed.channels[1])
            .execute(&owner)
            .await,
    );
    let stale = api(&browser.app, "GET", &continuation, &beta, "", 409).await;
    assert!(
        stale["error"]["code"] == "cursor_stale",
        "unexpected cursor rejection"
    );
    only_id(
        &api(
            &browser.app,
            "GET",
            &format!("{base}/channels"),
            &beta,
            "",
            200,
        )
        .await,
        seed.channels[1],
    );

    checked(
        sqlx::query(
            "UPDATE memberships SET fresh_until=now()-interval '1 second' WHERE channel_id=$1",
        )
        .bind(seed.channels[1])
        .execute(&owner)
        .await,
    );
    api(
        &browser.app,
        "GET",
        &format!("{base}/messages/{}", seed.messages[1]),
        &beta,
        "",
        404,
    )
    .await;
    // PgStore::policy_epoch rejects a workspace with no remaining eligible membership.
    api(
        &browser.app,
        "GET",
        &format!("{base}/status"),
        &beta,
        "",
        404,
    )
    .await;
    checked(
        sqlx::query(
            "UPDATE memberships SET fresh_until=now()+interval '1 hour' WHERE channel_id=$1",
        )
        .bind(seed.channels[1])
        .execute(&owner)
        .await,
    );

    // Real INSERT permission failure must not publish a session or replay proof.
    let pending = browser.verified("UALPHA").await;
    grant_insert(&owner, &cfg, false).await;
    let failed = checked(
        browser
            .app
            .clone()
            .oneshot(request("POST", "/auth/slack/complete", &pending, ""))
            .await,
    );
    grant_insert(&owner, &cfg, true).await;
    assert!(
        failed.status().as_u16() == 503 && !failed.headers().contains_key(header::SET_COOKIE),
        "failed DB insertion published session"
    );
    let replay = send(
        &browser.app,
        request("POST", "/auth/slack/complete", &pending, ""),
        400,
    )
    .await;
    assert!(
        !replay.headers().contains_key(header::SET_COOKIE),
        "failed completion proof was reusable"
    );

    let alpha = browser.login("UALPHA").await;
    checked(
        sqlx::query(
            "UPDATE sessions SET expires_at=now()-interval '1 second' WHERE token_digest=$1",
        )
        .bind(
            checked(session_digest(
                alpha.split_once('=').expect("session pair missing").1,
            ))
            .as_slice(),
        )
        .execute(&owner)
        .await,
    );
    api(&browser.app, "GET", "/api/v1/me", &alpha, "", 401).await;
    checked(
        sqlx::query("UPDATE principals SET status='disabled' WHERE id=$1")
            .bind(seed.principals[1])
            .execute(&owner)
            .await,
    );
    api(&browser.app, "GET", "/api/v1/me", &beta, "", 401).await;
    browser.refuse_login("UBETA").await;
    checked(
        sqlx::query("UPDATE principals SET status='enabled' WHERE id=$1")
            .bind(seed.principals[1])
            .execute(&owner)
            .await,
    );
    api(&browser.app, "GET", "/api/v1/me", &beta, "", 401).await;

    // Deterministic revoke-first overlap: hold the administrator's transaction
    // lock, observe the HTTP completion's DB waiter, then commit the revocation.
    // pg_blocking_pids is the synchronization witness; there are no timed sleeps.
    let pending = browser.verified("UBETA").await;
    let mut tx = checked(owner.begin().await);
    let blocker: i32 = checked(
        sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *tx)
            .await,
    );
    checked(
        sqlx::query(
            "UPDATE browser_login_policies SET enabled=false WHERE slack_identity_link_id=$1",
        )
        .bind(seed.links[1])
        .execute(&mut *tx)
        .await,
    );
    let app = browser.app.clone();
    let completion = tokio::spawn(async move {
        checked(
            app.oneshot(request("POST", "/auth/slack/complete", &pending, ""))
                .await,
        )
    });
    checked(tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let waiting: bool = checked(sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE datname=current_database() AND usename=$1 AND $2=ANY(pg_blocking_pids(pid)))")
                .bind(&cfg.web_user).bind(blocker).fetch_one(&owner).await);
            if waiting { break; }
            tokio::task::yield_now().await;
        }
    }).await);
    checked(tx.commit().await);
    let denied = checked(checked(
        tokio::time::timeout(Duration::from_secs(15), completion).await,
    ));
    assert!(
        denied.status().as_u16() == 400 && !denied.headers().contains_key(header::SET_COOKIE),
        "concurrent administrative revoke lost to issuance"
    );

    identity_lifecycle(&owner, &manager, &browser, &seed).await;

    let alpha = browser.login("UALPHA").await;
    let replacement = Uuid::new_v4();
    checked(
        sqlx::query("INSERT INTO principals (id,display_name) VALUES ($1,'Synthetic replacement')")
            .bind(replacement)
            .execute(&owner)
            .await,
    );
    checked(
        sqlx::query("UPDATE slack_identity_links SET principal_id=$1 WHERE id=$2")
            .bind(replacement)
            .bind(seed.links[0])
            .execute(&owner)
            .await,
    );
    api(&browser.app, "GET", "/api/v1/me", &alpha, "", 401).await;
    browser.refuse_login("UALPHA").await;
    checked(
        sqlx::query("UPDATE slack_identity_links SET principal_id=$1 WHERE id=$2")
            .bind(seed.principals[0])
            .bind(seed.links[0])
            .execute(&owner)
            .await,
    );
    checked(manager.set_login_enabled(seed.links[0], true).await);
    api(&browser.app, "GET", "/api/v1/me", &alpha, "", 401).await;
    replace_identity(&owner, &manager, &browser, &seed).await;
    // No DROP/cleanup: the parent retains the exact fixture for inspection.
}

/// Extended (AI client) sessions: issued only to a listed principal from a
/// browser login, read exactly like that browser session, keep its provenance,
/// cannot renew themselves and are revoked by logout.
async fn ai_session_acceptance(
    owner: &PgPool,
    web_pool: &PgPool,
    browser: &Browser,
    seed: &Seed,
    cookies: &[String; 2],
) {
    let app = checked(
        slacklogger::browser_entry::router_with_ai_sessions(
            checked(PgStore::new(web_pool.clone(), vec![17; 32])),
            browser.service.clone(),
            PUBLIC,
            Some(slacklogger::api::AiSessionConfig {
                ttl: Duration::from_secs(7 * 86_400),
                principals: std::collections::BTreeSet::from([seed.principals[0]]),
            }),
        )
        .await,
    );
    let path = "/api/v1/me/ai-session";
    api(&app, "POST", path, &cookies[1], "", 403).await;
    let issued = api(&app, "POST", path, &cookies[0], "", 200).await;
    assert_eq!(issued["cookie"], web::SESSION_COOKIE);
    let secret = issued["session"]
        .as_str()
        .expect("extended secret missing")
        .to_owned();
    let extended = format!("{}={secret}", web::SESSION_COOKIE);
    assert!(
        extended != cookies[0],
        "extended session reused the browser secret"
    );
    let caller = cookies[0].split_once('=').expect("session pair missing").1;
    let provenance: (bool, f64) = checked(
        sqlx::query_as(
            "SELECT e.slack_identity_link_id = b.slack_identity_link_id \
                 AND e.browser_workspace_id = b.browser_workspace_id \
                 AND e.browser_generation = b.browser_generation \
                 AND e.principal_id = b.principal_id, \
                 extract(epoch FROM e.expires_at - e.created_at)::float8 \
             FROM sessions e, sessions b WHERE e.token_digest = $1 AND b.token_digest = $2",
        )
        .bind(checked(session_digest(&secret)).as_slice())
        .bind(checked(session_digest(caller)).as_slice())
        .fetch_one(owner)
        .await,
    );
    assert!(provenance.0, "extended session lost browser provenance");
    assert!(
        (provenance.1 - 7.0 * 86_400.0).abs() < 300.0,
        "extended lifetime mismatch"
    );
    let me = api(&app, "GET", "/api/v1/me", &extended, "", 200).await;
    assert_eq!(me["id"], seed.principals[0].to_string());
    let channels = format!("/api/v1/workspaces/{}/channels", seed.workspace);
    assert_eq!(
        api(&app, "GET", &channels, &extended, "", 200).await,
        api(&app, "GET", &channels, &cookies[0], "", 200).await,
        "extended session scope differs from its browser session"
    );
    api(&app, "POST", path, &extended, "", 403).await;
    send(
        &app,
        request("POST", "/auth/slack/logout", &extended, ""),
        204,
    )
    .await;
    api(&app, "GET", "/api/v1/me", &extended, "", 401).await;
    api(&app, "GET", "/api/v1/me", &cookies[0], "", 200).await;
}

async fn identity_lifecycle(
    owner: &PgPool,
    manager: &PgBrowserSessions,
    browser: &Browser,
    seed: &Seed,
) {
    for (disable, restore) in [
        (
            "UPDATE slack_users SET deleted=true WHERE workspace_id=$1 AND slack_user_id='UALPHA'",
            "UPDATE slack_users SET deleted=false WHERE workspace_id=$1 AND slack_user_id='UALPHA'",
        ),
        (
            "UPDATE slack_users SET bot_id='BSYNTHETIC' WHERE workspace_id=$1 AND slack_user_id='UALPHA'",
            "UPDATE slack_users SET bot_id=NULL WHERE workspace_id=$1 AND slack_user_id='UALPHA'",
        ),
        (
            "UPDATE workspaces SET state='disabled' WHERE id=$1",
            "UPDATE workspaces SET state='enabled' WHERE id=$1",
        ),
    ] {
        let old = browser.login("UALPHA").await;
        api(&browser.app, "GET", "/api/v1/me", &old, "", 200).await;
        checked(
            sqlx::query(disable)
                .bind(seed.workspace)
                .execute(owner)
                .await,
        );
        api(&browser.app, "GET", "/api/v1/me", &old, "", 401).await;
        browser.refuse_login("UALPHA").await;
        checked(
            sqlx::query(restore)
                .bind(seed.workspace)
                .execute(owner)
                .await,
        );
        api(&browser.app, "GET", "/api/v1/me", &old, "", 401).await;
        browser.refuse_login("UALPHA").await; // Restoring metadata is not approval.
        checked(manager.set_login_enabled(seed.links[0], true).await);
        api(&browser.app, "GET", "/api/v1/me", &old, "", 401).await;
        let fresh = browser.login("UALPHA").await;
        api(&browser.app, "GET", "/api/v1/me", &fresh, "", 200).await;
    }
    // Workspace invalidation also disabled Beta's policy; restore deliberately.
    checked(manager.set_login_enabled(seed.links[1], true).await);

    let old = browser.login("UALPHA").await;
    let extra = Uuid::new_v4();
    checked(
        sqlx::query("INSERT INTO slack_users (workspace_id,slack_user_id) VALUES ($1,$2)")
            .bind(seed.workspace)
            .bind("UEXTRA")
            .execute(owner)
            .await,
    );
    checked(sqlx::query("INSERT INTO slack_identity_links (id,principal_id,workspace_id,slack_user_id,verified_at) VALUES ($1,$2,$3,$4,now())")
        .bind(extra).bind(seed.principals[0]).bind(seed.workspace).bind("UEXTRA").execute(owner).await);
    api(&browser.app, "GET", "/api/v1/me", &old, "", 401).await;
    browser.refuse_login("UALPHA").await;
    checked(
        sqlx::query("DELETE FROM slack_identity_links WHERE id=$1")
            .bind(extra)
            .execute(owner)
            .await,
    );
    api(&browser.app, "GET", "/api/v1/me", &old, "", 401).await;
    checked(manager.set_login_enabled(seed.links[0], true).await);
    api(&browser.app, "GET", "/api/v1/me", &old, "", 401).await;
    let fresh = browser.login("UALPHA").await;
    api(&browser.app, "GET", "/api/v1/me", &fresh, "", 200).await;
}

async fn replace_identity(
    owner: &PgPool,
    manager: &PgBrowserSessions,
    browser: &Browser,
    seed: &Seed,
) {
    // Repeat using the *same* identity-link UUID, first replacing just the link,
    // then physically deleting/reinserting the Slack user as well. RESTRICT FKs
    // require removal of its link and membership before physical user DELETE.
    // Consequently this proves no resurrection through legal replacement, but
    // does not isolate a DELETE trigger: link deletion also cascades sessions.
    for delete_user in [false, true] {
        let old = browser.login("UALPHA").await;
        api(&browser.app, "GET", "/api/v1/me", &old, "", 200).await;
        checked(
            sqlx::query("DELETE FROM slack_identity_links WHERE id=$1")
                .bind(seed.links[0])
                .execute(owner)
                .await,
        );
        api(&browser.app, "GET", "/api/v1/me", &old, "", 401).await;
        browser.refuse_login("UALPHA").await;
        if delete_user {
            checked(
                sqlx::query("DELETE FROM memberships WHERE workspace_id=$1 AND slack_user_id=$2")
                    .bind(seed.workspace)
                    .bind("UALPHA")
                    .execute(owner)
                    .await,
            );
            let deleted = checked(
                sqlx::query("DELETE FROM slack_users WHERE workspace_id=$1 AND slack_user_id=$2")
                    .bind(seed.workspace)
                    .bind("UALPHA")
                    .execute(owner)
                    .await,
            );
            assert!(
                deleted.rows_affected() == 1,
                "physical user deletion did not occur"
            );
            api(&browser.app, "GET", "/api/v1/me", &old, "", 401).await;
            browser.refuse_login("UALPHA").await;
            checked(
                sqlx::query("INSERT INTO slack_users (workspace_id,slack_user_id) VALUES ($1,$2)")
                    .bind(seed.workspace)
                    .bind("UALPHA")
                    .execute(owner)
                    .await,
            );
            checked(sqlx::query("INSERT INTO memberships (workspace_id,channel_id,slack_user_id,state,checked_at,fresh_until) VALUES ($1,$2,$3,'active',now(),now()+interval '1 hour')")
                .bind(seed.workspace).bind(seed.channels[0]).bind("UALPHA").execute(owner).await);
        }
        checked(sqlx::query("INSERT INTO slack_identity_links (id,principal_id,workspace_id,slack_user_id,verified_at) VALUES ($1,$2,$3,$4,now())")
            .bind(seed.links[0]).bind(seed.principals[0]).bind(seed.workspace).bind("UALPHA").execute(owner).await);
        browser.refuse_login("UALPHA").await; // Replacement has no approval policy.
        api(&browser.app, "GET", "/api/v1/me", &old, "", 401).await;
        checked(manager.set_login_enabled(seed.links[0], true).await);
        api(&browser.app, "GET", "/api/v1/me", &old, "", 401).await;
        let fresh = browser.login("UALPHA").await;
        let me = api(&browser.app, "GET", "/api/v1/me", &fresh, "", 200).await;
        assert!(
            me["id"] == seed.principals[0].to_string(),
            "replacement bound wrong principal"
        );
        only_id(
            &api(
                &browser.app,
                "GET",
                &format!("/api/v1/workspaces/{}/channels", seed.workspace),
                &fresh,
                "",
                200,
            )
            .await,
            seed.channels[0],
        );
        api(&browser.app, "GET", "/api/v1/me", &old, "", 401).await;
    }
}
