//! Explicit browser-only composition; this does not start or enable a listener.

use std::{sync::Arc, time::Duration};

use archive_adapters::{PgBrowserSessions, PgStore};
use archive_auth::{AuthError, login::LoginService, session::BrowserSessionStore};
use axum::Router;

/// Admit the archive pool before composing login and archive routes. Deriving
/// session storage from that exact pool prevents cross-database or owner-reader
/// composition. One shared instance owns issuance, logout and API validation.
pub async fn router(
    store: PgStore,
    login: Arc<LoginService>,
    public_origin: &str,
) -> Result<Router, AuthError> {
    router_with_ai_sessions(store, login, public_origin, None).await
}

/// `router` plus extended (AI client) session issuance when configured.
pub async fn router_with_ai_sessions(
    store: PgStore,
    login: Arc<LoginService>,
    public_origin: &str,
    ai_sessions: Option<crate::api::AiSessionConfig>,
) -> Result<Router, AuthError> {
    router_with_features(store, login, public_origin, ai_sessions, None).await
}

/// `router` with each optional feature: extended sessions and attachments.
pub async fn router_with_features(
    store: PgStore,
    login: Arc<LoginService>,
    public_origin: &str,
    ai_sessions: Option<crate::api::AiSessionConfig>,
    attachments: Option<crate::attachment_delivery::AttachmentDelivery>,
) -> Result<Router, AuthError> {
    let session_store = PgBrowserSessions::new(store.pool().clone());
    let session_store = if login.requires_directory_admission() {
        session_store.require_directory_for_teams(login.directory_teams())
    } else {
        session_store
    };
    tokio::time::timeout(Duration::from_secs(15), session_store.check_role())
        .await
        .map_err(|_| AuthError::Unavailable)??;
    let sessions: Arc<dyn BrowserSessionStore> = Arc::new(session_store);
    let auth = archive_auth::web::router_with_sessions(login, sessions.clone(), public_origin)?;
    let api = crate::api::browser_router_with_features(
        store,
        sessions,
        public_origin,
        ai_sessions,
        attachments,
    )?;
    // Both routers already have absolute paths. Only `auth` owns a root
    // fallback; the API fallback is nested under /api/v1, so merging neither
    // doubles prefixes nor creates competing root fallback handlers.
    Ok(crate::browser_ui::attach(auth.merge(api)))
}
