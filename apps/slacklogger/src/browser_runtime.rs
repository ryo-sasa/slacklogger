//! Explicit, loopback-only browser runtime. No migration or provisioning path.
//!
//! Commands: `slacklogger-web --config /absolute/settings.json check` and
//! `slacklogger-web --config /absolute/settings.json serve`. No default action.
//! `check` opens only the settings and its three explicitly named files; it
//! constructs no SQLx pool, HTTP client, Tokio runtime, or listener.
//!
//! Settings are strict JSON version 1 with `public_origin`, `listen_port`,
//! `database_url_file`, `cursor_key_file`, `slack_credentials_file`,
//! `allowed_identities: [{team_id, user_id}]`, and optional
//! `session_ttl_seconds` (default 3600, range 1..=86400). Every file path must
//! be absolute, normalized, and symlink-free; files must be owner-only 0600,
//! owned by the effective user, regular, and single-link.
//! Version 2 replaces `allowed_identities` with one explicit `allowed_team`;
//! directory registration and current DB policy still govern session issuance.
//! Optional `ai_session: {ttl_seconds, principals}` (2..=90 days; 1..=64
//! canonical principal UUIDs) enables `POST /api/v1/me/ai-session`, which lets a
//! listed principal turn a browser login into an extended session for a
//! non-browser (AI) client. Absent means disabled.
//! A `workspace-icons` directory beside the settings file holds the workspace
//! icons; it is optional and read on each request.
//!
//! Optional `attachments: {object_root, key, max_plaintext_bytes}` serves
//! stored attachments. `key` is `{"identity_file": "/…"}` or
//! `{"openbao": {address, mount, path, field, token_file}}`;
//! `max_plaintext_bytes` defaults to 2 GiB and cannot exceed 4 GiB. Neither the
//! object root nor the key is opened by `check` or required to start: while
//! one is unusable, only attachments are unavailable. Absent means disabled.
//!
//! Database URLs deliberately support only
//! `postgres://USER:PASSWORD@HOST:PORT/DATABASE` (also `postgresql://`). All
//! fields, including the password delimiter and nonzero port, are mandatory.
//! HOST is a literal loopback IP (IPv6 bracketed) or a percent-encoded absolute
//! Unix socket directory. No query, fragment, service, passfile, or DNS lookup.
//! USER/DATABASE use ASCII letters, digits and underscores, at most 63 bytes.
//! An explicitly empty password permits local peer/trust authentication.
//! Ambient `PG*` variables are rejected, including during offline checking.
//!
//! The public origin must be canonical HTTPS with a plain ASCII DNS name and optional
//! nondefault port, with no path other than an optional final slash. TLS must
//! terminate at a trusted same-machine reverse proxy. This module never enables
//! or configures that proxy. Loopback binding is not isolation from local users.

use archive_adapters::PgStore;
use archive_auth::{
    CALLBACK_PATH, IdentityProvider,
    credentials::SlackOidcCredentials,
    login::{LoginConfig, LoginService},
    oidc::SlackOidcProvider,
};
use archive_objects::{HARD_MAX_PLAINTEXT_BYTES, ObjectLimits};
use axum::Router;
use serde::Deserialize;
use sqlx::{
    ConnectOptions, PgPool,
    postgres::{PgConnectOptions, PgPoolOptions, PgSslMode},
};

use crate::{
    attachment_delivery::AttachmentDelivery,
    attachment_key::{KeyDocument, KeySource},
    custom_emoji::CustomEmoji,
    mention_viewers::MentionViewers,
    workspace_icon::WorkspaceIcons,
};
use std::{
    collections::BTreeSet,
    ffi::OsString,
    fs::{File, Metadata},
    io::Read,
    net::{IpAddr, Ipv4Addr, SocketAddrV4},
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::Duration,
};

const SETTINGS_LIMIT: usize = 128 * 1024;
const DATABASE_LIMIT: usize = 8192;
const CREDENTIALS_LIMIT: usize = 4096;
const STARTUP_TIMEOUT: Duration = Duration::from_secs(20);
const DRAIN_TIMEOUT: Duration = Duration::from_secs(10);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

/// Safe categories only: no source errors, paths, URLs, or supplied values.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum RuntimeError {
    #[error("browser_configuration_invalid")]
    Configuration,
    #[error("browser_file_invalid")]
    File,
    #[error("browser_environment_invalid")]
    Environment,
    #[error("browser_database_unavailable")]
    Database,
    #[error("browser_admission_rejected")]
    Admission,
    #[error("browser_provider_unavailable")]
    Provider,
    #[error("browser_listener_unavailable")]
    Listener,
    #[error("browser_signal_unavailable")]
    Signal,
    #[error("browser_shutdown_timeout")]
    Shutdown,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    version: u32,
    public_origin: String,
    listen_port: u16,
    database_url_file: PathBuf,
    cursor_key_file: PathBuf,
    slack_credentials_file: PathBuf,
    allowed_identities: Option<Vec<Identity>>,
    allowed_team: Option<String>,
    #[serde(default = "default_session_ttl")]
    session_ttl_seconds: u64,
    #[serde(default)]
    ai_session: Option<AiSessionDocument>,
    #[serde(default)]
    attachments: Option<AttachmentsDocument>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AttachmentsDocument {
    object_root: PathBuf,
    key: KeyDocument,
    #[serde(default)]
    max_plaintext_bytes: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AiSessionDocument {
    ttl_seconds: u64,
    principals: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Identity {
    team_id: String,
    user_id: String,
}

fn default_session_ttl() -> u64 {
    3600
}

struct Settings {
    public_origin: String,
    listen_port: u16,
    database: Database,
    cursor_key: Vec<u8>,
    login: LoginConfig,
    ai_sessions: Option<crate::api::AiSessionConfig>,
    attachments: Option<AttachmentDelivery>,
    workspace_icons: WorkspaceIcons,
    custom_emoji: CustomEmoji,
    mention_viewers: MentionViewers,
}

/// Opaque checked configuration. Intentionally neither Debug nor Serialize.
pub struct CheckedConfig {
    settings: Settings,
    credentials: SlackOidcCredentials,
}

impl CheckedConfig {
    /// This is the only possible listening address; there is no host override.
    pub fn listen_address(&self) -> SocketAddrV4 {
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, self.settings.listen_port)
    }
}

pub(crate) struct Database {
    host: String,
    port: u16,
    username: String,
    password: String,
    database: String,
}

/// SQLx's constructors consult these variables even without a passfile. Reject
/// rather than mutate the process environment (which is unsafe in Rust 2024).
/// Embedders must not concurrently mutate the process environment.
pub(crate) fn check_environment() -> Result<(), RuntimeError> {
    if std::env::vars_os().any(|(name, _)| name.as_encoded_bytes().starts_with(b"PG")) {
        return Err(RuntimeError::Environment);
    }
    Ok(())
}

/// Pure local validation, with no async runtime or network construction needed.
pub fn check(path: impl AsRef<Path>) -> Result<CheckedConfig, RuntimeError> {
    check_environment()?;
    let bytes = read_private_file(path.as_ref(), SETTINGS_LIMIT)?;
    let doc: Document = serde_json::from_slice(&bytes).map_err(|_| RuntimeError::Configuration)?;
    if doc.listen_port == 0 || !(1..=86400).contains(&doc.session_ttl_seconds) {
        return Err(RuntimeError::Configuration);
    }
    let public_origin = public_origin(&doc.public_origin)?;
    let mut allowed_identities = BTreeSet::new();
    let mut allowed_teams = BTreeSet::new();
    let identities = match (doc.version, doc.allowed_identities, doc.allowed_team) {
        (1, Some(identities), None) if (1..=1024).contains(&identities.len()) => identities,
        (2, None, Some(team)) if slack_id(&team, b'T') => {
            allowed_teams.insert(team);
            Vec::new()
        }
        _ => return Err(RuntimeError::Configuration),
    };
    for identity in identities {
        if !slack_id(&identity.team_id, b'T')
            || !(slack_id(&identity.user_id, b'U') || slack_id(&identity.user_id, b'W'))
            || !allowed_identities.insert((identity.team_id, identity.user_id))
        {
            return Err(RuntimeError::Configuration);
        }
    }
    let ai_sessions = match doc.ai_session {
        None => None,
        Some(ai) => {
            let ttl = Duration::from_secs(ai.ttl_seconds);
            archive_auth::session::extended_ttl_seconds(ttl)
                .map_err(|_| RuntimeError::Configuration)?;
            if !(1..=64).contains(&ai.principals.len()) {
                return Err(RuntimeError::Configuration);
            }
            let mut principals = BTreeSet::new();
            for value in &ai.principals {
                let id = uuid::Uuid::parse_str(value).map_err(|_| RuntimeError::Configuration)?;
                if id.is_nil() || id.hyphenated().to_string() != *value || !principals.insert(id) {
                    return Err(RuntimeError::Configuration);
                }
            }
            Some(crate::api::AiSessionConfig { ttl, principals })
        }
    };
    let attachments = doc.attachments.map(attachment_delivery).transpose()?;
    let database = Database::parse(&read_private_file(&doc.database_url_file, DATABASE_LIMIT)?)?;
    let cursor_bytes = read_private_file(&doc.cursor_key_file, 65)?;
    let cursor_text = one_line(&cursor_bytes)?;
    if cursor_text.len() != 64
        || !cursor_text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(RuntimeError::Configuration);
    }
    let cursor_key = cursor_text
        .as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| (hex_digit(pair[0]).unwrap() << 4) | hex_digit(pair[1]).unwrap())
        .collect();

    // Parse the already descriptor-validated bytes. Using `load(path)` here
    // would reopen an ancestor pathname after validation. Reuse the existing
    // credential constructor's value checks without introducing that race.
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct CredentialsDocument {
        version: u32,
        client_id: String,
        client_secret: String,
    }
    let credentials_bytes = read_private_file(&doc.slack_credentials_file, CREDENTIALS_LIMIT)?;
    let credentials: CredentialsDocument =
        serde_json::from_slice(&credentials_bytes).map_err(|_| RuntimeError::Configuration)?;
    if credentials.version != 1 {
        return Err(RuntimeError::Configuration);
    }
    let credentials = SlackOidcCredentials::new(credentials.client_id, credentials.client_secret)
        .map_err(|_| RuntimeError::Configuration)?;
    Ok(CheckedConfig {
        settings: Settings {
            public_origin,
            listen_port: doc.listen_port,
            database,
            cursor_key,
            login: LoginConfig {
                allowed_identities,
                allowed_teams,
                session_ttl: Duration::from_secs(doc.session_ttl_seconds),
                ..LoginConfig::default()
            },
            ai_sessions,
            attachments,
            // `read_private_file` accepted the path, so it has a parent.
            workspace_icons: WorkspaceIcons::new(
                path.as_ref()
                    .parent()
                    .ok_or(RuntimeError::Configuration)?
                    .join(crate::workspace_icon::DIRECTORY_NAME),
            ),
            custom_emoji: CustomEmoji::new(
                path.as_ref()
                    .parent()
                    .ok_or(RuntimeError::Configuration)?
                    .join(crate::custom_emoji::DIRECTORY_NAME),
            ),
            mention_viewers: MentionViewers::from_environment(),
        },
        credentials,
    })
}

/// Offline validation only.
fn attachment_delivery(document: AttachmentsDocument) -> Result<AttachmentDelivery, RuntimeError> {
    normalized_absolute(&document.object_root).map_err(|_| RuntimeError::Configuration)?;
    let limits = match document.max_plaintext_bytes {
        None => ObjectLimits::default(),
        Some(bytes) if (1..=HARD_MAX_PLAINTEXT_BYTES).contains(&bytes) => {
            ObjectLimits::for_plaintext(bytes)
        }
        Some(_) => return Err(RuntimeError::Configuration),
    };
    let key = KeySource::parse(document.key).map_err(|_| RuntimeError::Configuration)?;
    Ok(AttachmentDelivery::new(document.object_root, limits, key))
}

pub(crate) fn slack_id(value: &str, prefix: u8) -> bool {
    (2..=64).contains(&value.len())
        && value.as_bytes()[0] == prefix
        && value
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

/// Select a workspace hint only when all allowed identities share one team.
/// Empty/multi-team allowlists have no hint; the provider validates the selected
/// ID, and LoginService still enforces the full team/user allowlist.
pub fn login_team_hint(login: &LoginConfig) -> Option<&str> {
    if !login.allowed_teams.is_empty() {
        return (login.allowed_teams.len() == 1 && login.allowed_identities.is_empty())
            .then(|| login.allowed_teams.first().map(String::as_str))
            .flatten();
    }
    let mut identities = login.allowed_identities.iter();
    let (team, _) = identities.next()?;
    identities
        .all(|(other, _)| other == team)
        .then_some(team.as_str())
}

fn public_origin(value: &str) -> Result<String, RuntimeError> {
    let origin = value.strip_suffix('/').unwrap_or(value);
    if origin.len() > 1900 {
        return Err(RuntimeError::Configuration);
    }
    let authority = origin
        .strip_prefix("https://")
        .ok_or(RuntimeError::Configuration)?;
    let (host, port) = match authority.split_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (authority, None),
    };
    if host.len() > 253
        || !host.contains('.')
        || !host
            .rsplit('.')
            .next()
            .is_some_and(|label| label.len() >= 2 && label.bytes().all(|b| b.is_ascii_lowercase()))
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.parse::<IpAddr>().is_ok()
        || host.split('.').any(|label| {
            label.is_empty()
                || label.len() > 63
                || label.starts_with('-')
                || label.ends_with('-')
                || label.starts_with("xn--")
                || !label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
    {
        return Err(RuntimeError::Configuration);
    }
    if let Some(port) = port {
        let number = parse_port(port)?;
        if number == 443 {
            return Err(RuntimeError::Configuration);
        }
    }
    Ok(origin.to_owned())
}

fn parse_port(value: &str) -> Result<u16, RuntimeError> {
    let port: u16 = value.parse().map_err(|_| RuntimeError::Configuration)?;
    if port == 0 || port.to_string() != value {
        return Err(RuntimeError::Configuration);
    }
    Ok(port)
}

fn one_line(bytes: &[u8]) -> Result<&str, RuntimeError> {
    let bytes = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    let value = std::str::from_utf8(bytes).map_err(|_| RuntimeError::Configuration)?;
    if value.is_empty() || value.chars().any(char::is_control) {
        return Err(RuntimeError::Configuration);
    }
    Ok(value)
}

impl Database {
    pub(crate) fn parse(bytes: &[u8]) -> Result<Self, RuntimeError> {
        let value = one_line(bytes)?;
        let rest = value
            .strip_prefix("postgres://")
            .or_else(|| value.strip_prefix("postgresql://"))
            .ok_or(RuntimeError::Configuration)?;
        if rest
            .bytes()
            .any(|b| !b.is_ascii_graphic() || b"?#\\".contains(&b))
        {
            return Err(RuntimeError::Configuration);
        }
        let (authority, database) = rest.split_once('/').ok_or(RuntimeError::Configuration)?;
        let (userinfo, endpoint) = authority
            .split_once('@')
            .ok_or(RuntimeError::Configuration)?;
        let (username, password) = userinfo
            .split_once(':')
            .ok_or(RuntimeError::Configuration)?;
        let (host, port) = endpoint
            .rsplit_once(':')
            .ok_or(RuntimeError::Configuration)?;
        let username = percent_decode(username)?;
        let database = percent_decode(database)?;
        let password = percent_decode(password)?;
        if !identifier(&username) || !identifier(&database) || endpoint.contains('@') {
            return Err(RuntimeError::Configuration);
        }
        let host = percent_decode(host)?;
        if host.starts_with('/') {
            normalized_absolute(Path::new(&host))?;
        } else {
            let literal = host
                .strip_prefix('[')
                .and_then(|s| s.strip_suffix(']'))
                .unwrap_or(&host);
            let ip: IpAddr = literal.parse().map_err(|_| RuntimeError::Configuration)?;
            if !ip.is_loopback() || (ip.is_ipv6() && !host.starts_with('[')) {
                return Err(RuntimeError::Configuration);
            }
        }
        // SQLx expects an unbracketed literal when a host is set directly.
        let host = host
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(&host)
            .to_owned();
        Ok(Self {
            host,
            port: parse_port(port)?,
            username,
            password,
            database,
        })
    }

    pub(crate) fn options(&self) -> Result<PgConnectOptions, RuntimeError> {
        check_environment()?;
        // Never call FromStr/new/default: those may read a default passfile or
        // log unknown URL parameters. Every effective connection field below
        // is explicit. SSL is disabled only for this local DB transport.
        Ok(PgConnectOptions::new_without_pgpass()
            .host(&self.host)
            .port(self.port)
            .username(&self.username)
            .password(&self.password)
            .database(&self.database)
            .ssl_mode(PgSslMode::Disable)
            .application_name("slacklogger-web")
            .options([
                ("statement_timeout", "10000"),
                ("lock_timeout", "3000"),
                ("idle_in_transaction_session_timeout", "10000"),
            ])
            .disable_statement_logging())
    }
}

fn identifier(value: &str) -> bool {
    (1..=63).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn hex_digit(value: u8) -> Option<u8> {
    match value {
        b'0'..=b'9' => Some(value - b'0'),
        b'a'..=b'f' => Some(value - b'a' + 10),
        b'A'..=b'F' => Some(value - b'A' + 10),
        _ => None,
    }
}

fn percent_decode(value: &str) -> Result<String, RuntimeError> {
    let mut result = Vec::with_capacity(value.len());
    let mut bytes = value.bytes();
    while let Some(byte) = bytes.next() {
        let byte = if byte == b'%' {
            let high = bytes
                .next()
                .and_then(hex_digit)
                .ok_or(RuntimeError::Configuration)?;
            let low = bytes
                .next()
                .and_then(hex_digit)
                .ok_or(RuntimeError::Configuration)?;
            (high << 4) | low
        } else {
            byte
        };
        result.push(byte);
    }
    let result = String::from_utf8(result).map_err(|_| RuntimeError::Configuration)?;
    if result.chars().any(char::is_control) {
        return Err(RuntimeError::Configuration);
    }
    Ok(result)
}

fn normalized_absolute(path: &Path) -> Result<(), RuntimeError> {
    if !path.is_absolute() {
        return Err(RuntimeError::File);
    }
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::RootDir | Component::Normal(_) => normalized.push(component.as_os_str()),
            _ => return Err(RuntimeError::File),
        }
    }
    if normalized.as_os_str() != path.as_os_str() || path == Path::new("/") {
        return Err(RuntimeError::File);
    }
    Ok(())
}

/// Open each component relative to the previous descriptor. Never follow an
/// ancestor symlink, even if the pathname changes while being traversed.
#[cfg(unix)]
fn open_private_file(path: &Path) -> Result<File, RuntimeError> {
    use std::ffi::CString;
    use std::os::{
        fd::{AsRawFd, FromRawFd},
        unix::ffi::OsStrExt,
    };
    normalized_absolute(path)?;
    let mut current = File::open("/").map_err(|_| RuntimeError::File)?;
    let components: Vec<_> = path.components().skip(1).collect();
    for (index, component) in components.iter().enumerate() {
        let name =
            CString::new(component.as_os_str().as_bytes()).map_err(|_| RuntimeError::File)?;
        let directory = if index + 1 < components.len() {
            libc::O_DIRECTORY
        } else {
            0
        };
        // SAFETY: current owns a live directory descriptor and name is a valid
        // NUL-terminated component. No descriptor escapes without File ownership.
        let fd = unsafe {
            libc::openat(
                current.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK | directory,
            )
        };
        if fd < 0 {
            return Err(RuntimeError::File);
        }
        // SAFETY: openat returned a fresh owned descriptor.
        current = unsafe { File::from_raw_fd(fd) };
    }
    Ok(current)
}

#[cfg(unix)]
fn valid_metadata(metadata: &Metadata, maximum: usize) -> bool {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    metadata.is_file()
        && metadata.uid() == uid
        && metadata.nlink() == 1
        && metadata.mode() & 0o7777 == 0o600
        && metadata.len() > 0
        && metadata.len() <= maximum as u64
}

#[cfg(unix)]
fn same_metadata(before: &Metadata, after: &Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    before.dev() == after.dev()
        && before.ino() == after.ino()
        && before.uid() == after.uid()
        && before.gid() == after.gid()
        && before.mode() == after.mode()
        && before.nlink() == after.nlink()
        && before.len() == after.len()
        && before.mtime() == after.mtime()
        && before.mtime_nsec() == after.mtime_nsec()
        && before.ctime() == after.ctime()
        && before.ctime_nsec() == after.ctime_nsec()
}

#[cfg(unix)]
pub(crate) fn read_private_file(path: &Path, maximum: usize) -> Result<Vec<u8>, RuntimeError> {
    let file = open_private_file(path)?;
    let before = file.metadata().map_err(|_| RuntimeError::File)?;
    if !valid_metadata(&before, maximum) {
        return Err(RuntimeError::File);
    }
    let mut bytes = Vec::with_capacity(maximum + 1);
    (&file)
        .take((maximum + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| RuntimeError::File)?;
    let after = file.metadata().map_err(|_| RuntimeError::File)?;
    // Reopen through the same no-symlink policy to detect path replacement too.
    let rebound = open_private_file(path)?
        .metadata()
        .map_err(|_| RuntimeError::File)?;
    if !valid_metadata(&after, maximum)
        || !same_metadata(&before, &after)
        || !same_metadata(&after, &rebound)
        || bytes.len() as u64 != after.len()
    {
        return Err(RuntimeError::File);
    }
    Ok(bytes)
}

#[cfg(not(unix))]
pub(crate) fn read_private_file(_path: &Path, _maximum: usize) -> Result<Vec<u8>, RuntimeError> {
    Err(RuntimeError::File)
}

async fn connect_router(
    settings: &Settings,
    provider: Arc<dyn IdentityProvider>,
) -> Result<(Router, PgPool), RuntimeError> {
    let login = Arc::new(
        LoginService::new(provider, settings.login.clone())
            .map_err(|_| RuntimeError::Configuration)?,
    );
    let pool = tokio::time::timeout(
        STARTUP_TIMEOUT,
        PgPoolOptions::new()
            .max_connections(4)
            .min_connections(0)
            .acquire_timeout(Duration::from_secs(5))
            .idle_timeout(Duration::from_secs(60))
            .max_lifetime(Duration::from_secs(600))
            .after_connect(|connection, _| {
                Box::pin(async move {
                    sqlx::query(
                        "SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL READ COMMITTED",
                    )
                    .execute(connection)
                    .await
                    .map_err(|_| sqlx::Error::Protocol("browser_database_unavailable".into()))?;
                    Ok(())
                })
            })
            .connect_with(settings.database.options()?),
    )
    .await
    .map_err(|_| RuntimeError::Database)?
    .map_err(|_| RuntimeError::Database)?;
    let store = PgStore::new(pool.clone(), settings.cursor_key.clone())
        .map_err(|_| RuntimeError::Configuration)?;
    // M2 derives session storage from this EXACT archive pool and admits its
    // nonowner, least-privilege role before any listener can be created.
    match crate::browser_entry::router_with_features(
        store,
        login,
        &settings.public_origin,
        settings.ai_sessions.clone(),
        settings.attachments.clone(),
    )
    .await
    {
        Ok(router) => Ok((
            router
                .layer(axum::Extension(settings.workspace_icons.clone()))
                .layer(axum::Extension(settings.custom_emoji.clone()))
                .layer(axum::Extension(settings.mention_viewers.clone())),
            pool,
        )),
        Err(_) => {
            let _ = tokio::time::timeout(CLOSE_TIMEOUT, pool.close()).await;
            Err(RuntimeError::Admission)
        }
    }
}

/// Injection seam for synthetic integration harnesses. Connects the configured
/// local DB and performs the identical M2 role admission, but binds no listener.
/// The binary never selects this provider from a flag or from configuration.
pub async fn router_with_provider(
    config: CheckedConfig,
    provider: Arc<dyn IdentityProvider>,
) -> Result<(Router, PgPool), RuntimeError> {
    connect_router(&config.settings, provider).await
}

/// Run the real Slack provider with fixed loopback binding and bounded shutdown.
/// No discovery request is made at startup; Slack is contacted only on login.
#[cfg(unix)]
pub async fn serve(config: CheckedConfig) -> Result<(), RuntimeError> {
    use std::future::IntoFuture;
    use tokio::signal::unix::{SignalKind, signal};
    let mut interrupt = signal(SignalKind::interrupt()).map_err(|_| RuntimeError::Signal)?;
    let mut terminate = signal(SignalKind::terminate()).map_err(|_| RuntimeError::Signal)?;
    let address = config.listen_address();
    let callback = format!("{}{CALLBACK_PATH}", config.settings.public_origin);
    let provider = Arc::new(
        SlackOidcProvider::new(config.credentials, &callback)
            .and_then(|provider| provider.with_team_hint(login_team_hint(&config.settings.login)))
            .map_err(|_| RuntimeError::Provider)?,
    );
    eprintln!("browser_starting");
    let attachments = config.settings.attachments.clone();
    let startup = connect_router(&config.settings, provider);
    let (router, pool) = tokio::select! {
        result = startup => result?,
        _ = interrupt.recv() => return Ok(()),
        _ = terminate.recv() => return Ok(()),
    };
    let listener = match tokio::net::TcpListener::bind(address).await {
        Ok(listener) => listener,
        Err(_) => {
            let _ = tokio::time::timeout(CLOSE_TIMEOUT, pool.close()).await;
            return Err(RuntimeError::Listener);
        }
    };
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = axum::serve(listener, router)
        .with_graceful_shutdown(async move {
            let _ = stopped.await;
        })
        .into_future();
    tokio::pin!(server);
    eprintln!("browser_ready_loopback");
    // The number only, so that a deployment can check that the list is read.
    match config.settings.mention_viewers.count() {
        Some(count) => eprintln!("browser_mention_viewers count={count}"),
        None => eprintln!("browser_mention_viewers unavailable"),
    }
    let upkeep = attachments
        .clone()
        .map(|delivery| tokio::spawn(delivery.maintain()));
    // Running downloads end first, so that a long one cannot outlast the
    // drain.
    let end_downloads = || {
        if let Some(delivery) = &attachments {
            delivery.shut_down();
        }
    };
    let result = tokio::select! {
        result = &mut server => result.map_err(|_| RuntimeError::Listener),
        _ = interrupt.recv() => {
            end_downloads();
            let _ = stop.send(());
            drain(&mut server).await
        },
        _ = terminate.recv() => {
            end_downloads();
            let _ = stop.send(());
            drain(&mut server).await
        },
    };
    end_downloads();
    if let Some(upkeep) = upkeep {
        upkeep.abort();
    }
    let closed = tokio::time::timeout(CLOSE_TIMEOUT, pool.close()).await;
    result?;
    closed.map_err(|_| RuntimeError::Shutdown)?;
    eprintln!("browser_stopped");
    Ok(())
}

#[cfg(unix)]
async fn drain<F>(server: F) -> Result<(), RuntimeError>
where
    F: std::future::Future<Output = std::io::Result<()>>,
{
    eprintln!("browser_draining");
    tokio::time::timeout(DRAIN_TIMEOUT, server)
        .await
        .map_err(|_| RuntimeError::Shutdown)?
        .map_err(|_| RuntimeError::Listener)
}

#[cfg(not(unix))]
pub async fn serve(_config: CheckedConfig) -> Result<(), RuntimeError> {
    Err(RuntimeError::Configuration)
}

/// Parse the CLI without ever displaying supplied arguments on failure.
/// `check` stays synchronous; only explicit `serve` builds a Tokio runtime.
pub fn run<I, T>(arguments: I) -> std::process::ExitCode
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    use clap::{Parser, Subcommand, error::ErrorKind};
    #[derive(Parser)]
    #[command(
        name = "slacklogger-web",
        bin_name = "slacklogger-web",
        version,
        about = "Loopback browser service behind a trusted HTTPS proxy"
    )]
    struct Cli {
        #[arg(long, value_name = "ABSOLUTE_PATH")]
        config: PathBuf,
        #[command(subcommand)]
        command: Command,
    }
    #[derive(Subcommand)]
    enum Command {
        /// Validate explicit local files without DB, HTTP, or listener activity.
        Check,
        /// Start the loopback-only browser service using the real Slack provider.
        Serve,
    }
    let cli = match Cli::try_parse_from(arguments) {
        Ok(cli) => cli,
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
            ) =>
        {
            let _ = error.print();
            return std::process::ExitCode::SUCCESS;
        }
        Err(_) => {
            eprintln!("browser_arguments_invalid");
            return std::process::ExitCode::from(2);
        }
    };
    let result = check(cli.config).and_then(|config| match cli.command {
        Command::Check => {
            println!("browser_check_ok");
            Ok(())
        }
        Command::Serve => {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .map_err(|_| RuntimeError::Configuration)?;
            let result = runtime.block_on(serve(config));
            // Bound teardown too, including any unfinished HTTP/SQLx tasks.
            runtime.shutdown_timeout(CLOSE_TIMEOUT);
            result
        }
    });
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            std::process::ExitCode::from(1)
        }
    }
}
