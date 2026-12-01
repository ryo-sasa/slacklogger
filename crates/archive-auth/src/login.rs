//! Bounded, process-local login transactions; not archive/DB authorization.
//!
//! HTTP integration contract: start, complete and logout are same-origin POSTs
//! protected by an exact configured Origin check and request-side CSRF protection
//! (never trust forwarded Host/Origin without a trusted proxy boundary). Set the
//! browser binding and session as host-only `__Host-` cookies with Secure,
//! HttpOnly, Path=/, SameSite=Lax, no Domain, and appropriate Max-Age. Do not put
//! secrets in HTML, URLs, logs, localStorage or browser-readable cookies. The
//! authorization URL necessarily contains state/nonce and must not be logged.
//! Slack's cross-site form_post callback requires no binding cookie: validate its
//! bounded form input, call callback, then redirect to a fixed same-origin page
//! which POSTs completion with the original binding cookie. State is NOT browser
//! proof. Never issue a session from callback; never accept a binding secret from
//! form/query input. Keep completion state transient, set Cache-Control: no-store
//! and Referrer-Policy: no-referrer, and clear the binding cookie on completion.
//! Apply HTTP body/rate/concurrency limits outside this library. Authentication
//! returns only an identity; every archive request still needs current DB grants.

use crate::{AuthError, IdentityProvider, VerifiedSlackIdentity};
use rand::RngCore;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeSet, HashMap},
    fmt,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

type Key = [u8; 32];
type Pair = (String, String);

/// OIDC admission only. Choose explicit identities or explicit workspace IDs;
/// database-backed callers still require current account and channel permission.
#[derive(Clone, Debug)]
pub struct LoginConfig {
    pub allowed_identities: BTreeSet<Pair>,
    pub allowed_teams: BTreeSet<String>,
    pub transaction_ttl: Duration,
    pub session_ttl: Duration,
    pub provider_timeout: Duration,
    pub max_transactions: usize,
    pub max_sessions: usize,
}

impl Default for LoginConfig {
    fn default() -> Self {
        Self {
            allowed_identities: BTreeSet::new(),
            allowed_teams: BTreeSet::new(),
            transaction_ttl: Duration::from_secs(300),
            session_ttl: Duration::from_secs(3600),
            provider_timeout: Duration::from_secs(15),
            max_transactions: 64,
            max_sessions: 512,
        }
    }
}

pub struct LoginStart {
    authorization_url: Zeroizing<String>,
    state: Zeroizing<String>,
    browser_secret: Zeroizing<String>,
}

impl LoginStart {
    pub fn authorization_url(&self) -> &str {
        &self.authorization_url
    }
    pub fn state(&self) -> &str {
        &self.state
    }
    pub fn browser_secret(&self) -> &str {
        &self.browser_secret
    }
}

pub struct LoginSession {
    secret: Zeroizing<String>,
    identity: VerifiedSlackIdentity,
    ttl: Duration,
}

impl LoginSession {
    pub fn secret(&self) -> &str {
        &self.secret
    }
    pub fn identity(&self) -> &VerifiedSlackIdentity {
        &self.identity
    }
    pub fn ttl(&self) -> Duration {
        self.ttl
    }
}

macro_rules! redacted_debug {
    ($($name:ident),+ $(,)?) => { $(
        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(concat!(stringify!($name), "([redacted])"))
            }
        }
    )+ };
}
redacted_debug!(LoginStart, LoginSession, LoginService);

enum Phase {
    Pending(Zeroizing<String>),
    Claimed,
    Verified(VerifiedSlackIdentity),
}

struct Transaction {
    browser: Key,
    expires: Instant,
    phase: Phase,
}

struct StoredSession {
    identity: VerifiedSlackIdentity,
    expires: Instant,
}

struct Store {
    allowed: BTreeSet<Pair>,
    teams: BTreeSet<String>,
    revoked: BTreeSet<Pair>,
    transactions: HashMap<Key, Transaction>,
    sessions: HashMap<Key, StoredSession>,
}

impl Store {
    fn prune(&mut self, now: Instant) {
        self.prune_transactions(now);
        self.sessions.retain(|_, session| session.expires > now);
    }

    fn prune_transactions(&mut self, now: Instant) {
        self.transactions.retain(|_, tx| tx.expires > now);
    }

    fn allows(&self, identity: &VerifiedSlackIdentity) -> bool {
        let pair = (identity.team_id().into(), identity.user_id().into());
        !self.revoked.contains(&pair)
            && (self.allowed.contains(&pair) || self.teams.contains(identity.team_id()))
    }

    fn consume_verified(
        &mut self,
        key: &Key,
        browser: &Key,
    ) -> Result<VerifiedSlackIdentity, AuthError> {
        let tx = self.transactions.get(key).ok_or(AuthError::Rejected)?;
        if !equal_key(&tx.browser, browser) {
            return Err(AuthError::Rejected);
        }
        let identity = match &tx.phase {
            Phase::Verified(identity) if self.allows(identity) => identity.clone(),
            _ => return Err(AuthError::Rejected),
        };
        self.transactions.remove(key);
        Ok(identity)
    }
}

/// Share one instance via Arc. A new instance invalidates its login transactions
/// and M1 memory sessions, but does not affect an external BrowserSessionStore.
/// Local revocation is permanent for this instance, including verification.
pub struct LoginService {
    provider: Arc<dyn IdentityProvider>,
    config: LoginConfig,
    store: Mutex<Store>,
    clock: Arc<dyn Fn() -> Instant + Send + Sync>,
}

impl LoginService {
    pub fn new(
        provider: Arc<dyn IdentityProvider>,
        config: LoginConfig,
    ) -> Result<Self, AuthError> {
        Self::with_clock(provider, config, Arc::new(Instant::now))
    }

    fn with_clock(
        provider: Arc<dyn IdentityProvider>,
        config: LoginConfig,
        clock: Arc<dyn Fn() -> Instant + Send + Sync>,
    ) -> Result<Self, AuthError> {
        if config.transaction_ttl.is_zero()
            || config.transaction_ttl > Duration::from_secs(300)
            || config.session_ttl.is_zero()
            || config.session_ttl > Duration::from_secs(86400)
            || config.provider_timeout.is_zero()
            || config.provider_timeout > Duration::from_secs(60)
            || !(1..=64).contains(&config.max_transactions)
            || !(1..=4096).contains(&config.max_sessions)
            || config.allowed_identities.len() > 1024
            || config.allowed_teams.len() > 128
            || (!config.allowed_identities.is_empty() && !config.allowed_teams.is_empty())
            || config.allowed_teams.iter().any(|team| {
                !(2..=64).contains(&team.len())
                    || !team.starts_with('T')
                    || !team
                        .bytes()
                        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
            })
            || config
                .allowed_identities
                .iter()
                .any(|(t, u)| t.is_empty() || u.is_empty() || t.len() > 128 || u.len() > 128)
        {
            return Err(AuthError::Configuration);
        }
        Ok(Self {
            provider,
            store: Mutex::new(Store {
                allowed: config.allowed_identities.clone(),
                teams: config.allowed_teams.clone(),
                revoked: BTreeSet::new(),
                transactions: HashMap::new(),
                sessions: HashMap::new(),
            }),
            config,
            clock,
        })
    }

    fn lock(&self) -> Result<MutexGuard<'_, Store>, AuthError> {
        self.store.lock().map_err(|_| AuthError::Unavailable)
    }

    /// Workspace-wide OIDC admission must also require fresh per-account
    /// directory evidence in the durable session store.
    pub fn requires_directory_admission(&self) -> bool {
        !self.config.allowed_teams.is_empty()
    }

    pub fn directory_teams(&self) -> &BTreeSet<String> {
        &self.config.allowed_teams
    }

    pub fn begin(&self) -> Result<LoginStart, AuthError> {
        let state = secret();
        let nonce = secret();
        let browser_secret = secret();
        let authorization_url = Zeroizing::new(self.provider.authorization_url(&state, &nonce)?);
        let mut store = self.lock()?;
        let now = (self.clock)();
        store.prune(now);
        if store.transactions.len() >= self.config.max_transactions {
            return Err(AuthError::Capacity);
        }
        let key = hash(&state);
        if store.transactions.contains_key(&key) {
            return Err(AuthError::Unavailable);
        }
        store.transactions.insert(
            key,
            Transaction {
                browser: hash(&browser_secret),
                expires: now + self.config.transaction_ttl,
                phase: Phase::Pending(nonce),
            },
        );
        Ok(LoginStart {
            authorization_url,
            state,
            browser_secret,
        })
    }

    /// Claims state before awaiting the provider. Failure/cancellation consumes it.
    /// No browser cookie is needed or trusted on this cross-site callback.
    pub async fn callback(&self, state: &str, code: &str) -> Result<(), AuthError> {
        let key = token_key(state)?;
        let nonce = {
            let mut store = self.lock()?;
            store.prune((self.clock)());
            let tx = store
                .transactions
                .get_mut(&key)
                .ok_or(AuthError::Rejected)?;
            if !matches!(tx.phase, Phase::Pending(_)) {
                return Err(AuthError::Rejected);
            }
            match std::mem::replace(&mut tx.phase, Phase::Claimed) {
                Phase::Pending(nonce) => nonce,
                _ => return Err(AuthError::Rejected),
            }
        };
        // Even malformed codes consume a valid claimed state.
        let verified = if code.is_empty() || code.len() > 4096 {
            Err(AuthError::Rejected)
        } else {
            tokio::time::timeout(
                self.config.provider_timeout,
                self.provider.verify_code(code, &nonce),
            )
            .await
            .unwrap_or(Err(AuthError::Unavailable))
        };
        let mut store = self.lock()?;
        store.prune((self.clock)());
        let identity = match verified {
            Ok(identity) => identity,
            Err(error) => {
                store.transactions.remove(&key);
                return Err(error);
            }
        };
        if !store.allows(&identity) {
            store.transactions.remove(&key);
            return Err(AuthError::Rejected);
        }
        let tx = store
            .transactions
            .get_mut(&key)
            .ok_or(AuthError::Rejected)?;
        if !matches!(tx.phase, Phase::Claimed) {
            return Err(AuthError::Rejected);
        }
        tx.phase = Phase::Verified(identity);
        Ok(())
    }

    /// Atomically consume a verified, unexpired transaction with browser proof.
    /// Does not mint a secret or create a memory session. External storage must
    /// perform its own final admission and revocation check when issuing a session.
    /// Once consumed, storage failure/cancellation cannot retry this transaction.
    /// A wrong browser is denied without deleting the legitimate browser's flow.
    pub fn consume_verified(
        &self,
        state: &str,
        browser_secret: &str,
    ) -> Result<(VerifiedSlackIdentity, Duration), AuthError> {
        let key = token_key(state)?;
        let browser = token_key(browser_secret)?;
        let mut store = self.lock()?;
        store.prune_transactions((self.clock)());
        let identity = store.consume_verified(&key, &browser)?;
        Ok((identity, self.config.session_ttl))
    }

    /// M1 memory-session completion; DB-backed callers use consume_verified.
    /// Same-origin completion proves possession of the original HttpOnly cookie.
    pub fn complete(&self, state: &str, browser_secret: &str) -> Result<LoginSession, AuthError> {
        let key = token_key(state)?;
        let browser = token_key(browser_secret)?;
        let mut store = self.lock()?;
        let now = (self.clock)();
        store.prune(now);
        // Keep consumption and insertion under one lock so revoke cannot race
        // between the allowlist check and publication of a new memory session.
        let identity = store.consume_verified(&key, &browser)?;
        // Consume a verified completion even when the session pool is full.
        if store.sessions.len() >= self.config.max_sessions {
            return Err(AuthError::Capacity);
        }
        let secret = secret();
        let session_key = hash(&secret);
        if store.sessions.contains_key(&session_key) {
            return Err(AuthError::Unavailable);
        }
        store.sessions.insert(
            session_key,
            StoredSession {
                identity: identity.clone(),
                expires: now + self.config.session_ttl,
            },
        );
        Ok(LoginSession {
            secret,
            identity,
            ttl: self.config.session_ttl,
        })
    }

    /// M1 memory sessions only; never use as authentication in DB-backed mode.
    pub fn authenticate(&self, secret: &str) -> Result<VerifiedSlackIdentity, AuthError> {
        let key = token_key(secret)?;
        let mut store = self.lock()?;
        store.prune((self.clock)());
        let session = store.sessions.get(&key).ok_or(AuthError::Rejected)?;
        if !store.allows(&session.identity) {
            return Err(AuthError::Rejected);
        }
        Ok(session.identity.clone())
    }

    /// Idempotent for well-formed tokens; HTTP caller must enforce logout CSRF.
    pub fn logout(&self, secret: &str) -> Result<(), AuthError> {
        let key = token_key(secret)?;
        let mut store = self.lock()?;
        store.prune((self.clock)());
        store.sessions.remove(&key);
        Ok(())
    }

    /// Local M1 revocation, not an external session store's administrative API.
    /// Never a user-supplied identity authorization shortcut.
    pub fn revoke(&self, team_id: &str, user_id: &str) -> Result<(), AuthError> {
        let mut store = self.lock()?;
        store.prune((self.clock)());
        if store.teams.contains(team_id) {
            let pair = (team_id.into(), user_id.into());
            if user_id.is_empty() || user_id.len() > 128 {
                return Err(AuthError::Configuration);
            }
            if store.revoked.len() >= 4096 && !store.revoked.contains(&pair) {
                return Err(AuthError::Capacity);
            }
            store.revoked.insert(pair);
        }
        store.allowed.remove(&(team_id.into(), user_id.into()));
        let matches =
            |id: &VerifiedSlackIdentity| id.team_id() == team_id && id.user_id() == user_id;
        store
            .sessions
            .retain(|_, session| !matches(&session.identity));
        store
            .transactions
            .retain(|_, tx| !matches!(&tx.phase, Phase::Verified(id) if matches(id)));
        // Pending/claimed flows have no trusted identity yet; callback consults
        // the now-revoked allowlist before publishing any verified result.
        Ok(())
    }
}

fn secret() -> Zeroizing<String> {
    let mut bytes = Zeroizing::new([0u8; 32]);
    rand::rng().fill_bytes(&mut *bytes);
    Zeroizing::new(hex::encode(bytes.as_slice()))
}

fn hash(value: &str) -> Key {
    Sha256::digest(value.as_bytes()).into()
}

fn token_key(value: &str) -> Result<Key, AuthError> {
    if value.len() != 64
        || !value
            .bytes()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    {
        return Err(AuthError::Rejected);
    }
    Ok(hash(value))
}

fn equal_key(a: &Key, b: &Key) -> bool {
    a.iter().zip(b).fold(0u8, |diff, (a, b)| diff | (a ^ b)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Semaphore;

    struct Fake {
        calls: AtomicUsize,
        nonces: Mutex<HashMap<String, String>>,
        entered: Semaphore,
        release: Semaphore,
        blocked: bool,
    }

    impl Fake {
        fn new(blocked: bool) -> Arc<Self> {
            Arc::new(Self {
                calls: AtomicUsize::new(0),
                nonces: Mutex::new(HashMap::new()),
                entered: Semaphore::new(0),
                release: Semaphore::new(0),
                blocked,
            })
        }
    }

    #[async_trait]
    impl IdentityProvider for Fake {
        fn authorization_url(&self, state: &str, nonce: &str) -> Result<String, AuthError> {
            self.nonces
                .lock()
                .unwrap()
                .insert(state.into(), nonce.into());
            Ok(format!(
                "https://synthetic.invalid/?state={state}&nonce={nonce}"
            ))
        }
        async fn verify_code(
            &self,
            code: &str,
            nonce: &str,
        ) -> Result<VerifiedSlackIdentity, AuthError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.entered.add_permits(1);
            if self.blocked {
                self.release.acquire().await.unwrap().forget();
            }
            if !self
                .nonces
                .lock()
                .unwrap()
                .values()
                .any(|expected| expected == nonce)
            {
                return Err(AuthError::Rejected);
            }
            match code {
                "a" => Ok(VerifiedSlackIdentity::synthetic("T", "A")),
                "b" => Ok(VerifiedSlackIdentity::synthetic("T", "B")),
                "other-team" => Ok(VerifiedSlackIdentity::synthetic("OTHER", "A")),
                "workspace-a" => Ok(VerifiedSlackIdentity::synthetic("TTEAM", "UA")),
                "workspace-b" => Ok(VerifiedSlackIdentity::synthetic("TTEAM", "UB")),
                "error" => Err(AuthError::Unavailable),
                _ => Err(AuthError::Rejected),
            }
        }
    }

    fn config() -> LoginConfig {
        LoginConfig {
            allowed_identities: [("T".into(), "A".into()), ("T".into(), "B".into())].into(),
            ..LoginConfig::default()
        }
    }

    fn timed(fake: Arc<Fake>, config: LoginConfig) -> (Arc<LoginService>, Arc<AtomicUsize>) {
        let elapsed = Arc::new(AtomicUsize::new(0));
        let time = elapsed.clone();
        let base = Instant::now();
        (
            Arc::new(
                LoginService::with_clock(
                    fake,
                    config,
                    Arc::new(move || {
                        base + Duration::from_secs(time.load(Ordering::SeqCst) as u64)
                    }),
                )
                .unwrap(),
            ),
            elapsed,
        )
    }

    async fn login(service: &LoginService, code: &str) -> LoginSession {
        let start = service.begin().unwrap();
        service.callback(start.state(), code).await.unwrap();
        service
            .complete(start.state(), start.browser_secret())
            .unwrap()
    }

    #[tokio::test]
    async fn success_browser_proof_and_replays() {
        let fake = Fake::new(false);
        let (service, _) = timed(fake.clone(), config());
        let start = service.begin().unwrap();
        assert_eq!(
            service
                .complete(start.state(), start.browser_secret())
                .unwrap_err(),
            AuthError::Rejected
        );
        assert_eq!(
            service.callback(&"0".repeat(64), "a").await,
            Err(AuthError::Rejected)
        );
        service.callback(start.state(), "a").await.unwrap();
        assert_eq!(
            service.callback(start.state(), "a").await,
            Err(AuthError::Rejected)
        );
        assert_eq!(
            service
                .complete(start.state(), &"0".repeat(64))
                .unwrap_err(),
            AuthError::Rejected
        );
        let session = service
            .complete(start.state(), start.browser_secret())
            .unwrap();
        assert_eq!(
            service.authenticate(session.secret()).unwrap().user_id(),
            "A"
        );
        assert_eq!(
            service
                .complete(start.state(), start.browser_secret())
                .unwrap_err(),
            AuthError::Rejected
        );
        assert_eq!(fake.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn workspace_admission_is_team_bound_and_individually_revocable() {
        let cfg = LoginConfig {
            allowed_teams: ["TTEAM".into()].into(),
            ..LoginConfig::default()
        };
        let (service, _) = timed(Fake::new(false), cfg.clone());
        let a = login(&service, "workspace-a").await;
        let b = login(&service, "workspace-b").await;
        let pending = service.begin().unwrap();
        service
            .callback(pending.state(), "workspace-a")
            .await
            .unwrap();
        service.revoke("TTEAM", "UA").unwrap();
        assert!(service.authenticate(a.secret()).is_err());
        assert!(
            service
                .consume_verified(pending.state(), pending.browser_secret())
                .is_err()
        );
        assert_eq!(service.authenticate(b.secret()).unwrap().user_id(), "UB");
        for code in ["workspace-a", "other-team"] {
            let start = service.begin().unwrap();
            assert_eq!(
                service.callback(start.state(), code).await,
                Err(AuthError::Rejected)
            );
        }
        let mut mixed = cfg.clone();
        mixed
            .allowed_identities
            .insert(("TTEAM".into(), "UA".into()));
        assert!(matches!(
            LoginService::new(Fake::new(false), mixed),
            Err(AuthError::Configuration)
        ));
        for value in ["*", "T", "Tteam", "TTEAM/OTHER"] {
            let mut invalid = cfg.clone();
            invalid.allowed_teams = [value.into()].into();
            assert!(matches!(
                LoginService::new(Fake::new(false), invalid),
                Err(AuthError::Configuration)
            ));
        }
    }

    #[tokio::test]
    async fn provider_failure_bad_nonce_and_disallowed_pair_consume_state() {
        for code in ["error", "bad-nonce", "other-team", ""] {
            let fake = Fake::new(false);
            let (service, _) = timed(fake.clone(), config());
            let start = service.begin().unwrap();
            if code == "bad-nonce" {
                fake.nonces.lock().unwrap().clear();
            }
            assert!(service.callback(start.state(), code).await.is_err());
            assert_eq!(
                service.callback(start.state(), "a").await,
                Err(AuthError::Rejected)
            );
            assert_eq!(
                service
                    .complete(start.state(), start.browser_secret())
                    .unwrap_err(),
                AuthError::Rejected
            );
        }
    }

    #[tokio::test]
    async fn concurrent_callback_has_single_exchange_and_no_lock_across_await() {
        let fake = Fake::new(true);
        let (service, _) = timed(fake.clone(), config());
        let start = service.begin().unwrap();
        let worker = service.clone();
        let state = start.state().to_owned();
        let task = tokio::spawn(async move { worker.callback(&state, "a").await });
        fake.entered.acquire().await.unwrap().forget();
        assert_eq!(
            service.callback(start.state(), "a").await,
            Err(AuthError::Rejected)
        );
        let _other = service.begin().unwrap();
        fake.release.add_permits(1);
        task.await.unwrap().unwrap();
        assert_eq!(fake.calls.load(Ordering::SeqCst), 1);
        service
            .complete(start.state(), start.browser_secret())
            .unwrap();
    }

    #[tokio::test]
    async fn expiry_and_revocation_during_verification() {
        for revoke in [false, true] {
            let fake = Fake::new(true);
            let (service, elapsed) = timed(fake.clone(), config());
            let start = service.begin().unwrap();
            let worker = service.clone();
            let state = start.state().to_owned();
            let task = tokio::spawn(async move { worker.callback(&state, "a").await });
            fake.entered.acquire().await.unwrap().forget();
            if revoke {
                service.revoke("T", "A").unwrap();
            } else {
                elapsed.store(300, Ordering::SeqCst);
            }
            fake.release.add_permits(1);
            assert_eq!(task.await.unwrap(), Err(AuthError::Rejected));
            assert_eq!(
                service
                    .complete(start.state(), start.browser_secret())
                    .unwrap_err(),
                AuthError::Rejected
            );
        }
    }

    #[tokio::test]
    async fn timeout_and_cancellation_consume_claim() {
        let fake = Fake::new(true);
        let mut cfg = config();
        cfg.provider_timeout = Duration::from_millis(1);
        let (service, _) = timed(fake, cfg);
        let start = service.begin().unwrap();
        assert_eq!(
            service.callback(start.state(), "a").await,
            Err(AuthError::Unavailable)
        );
        assert_eq!(
            service.callback(start.state(), "a").await,
            Err(AuthError::Rejected)
        );

        let fake = Fake::new(true);
        let (service, elapsed) = timed(fake.clone(), config());
        let start = service.begin().unwrap();
        let worker = service.clone();
        let state = start.state().to_owned();
        let task = tokio::spawn(async move { worker.callback(&state, "a").await });
        fake.entered.acquire().await.unwrap().forget();
        task.abort();
        assert!(task.await.is_err());
        assert_eq!(
            service.callback(start.state(), "a").await,
            Err(AuthError::Rejected)
        );
        elapsed.store(300, Ordering::SeqCst);
        service.begin().unwrap();
        assert_eq!(service.lock().unwrap().transactions.len(), 1);
    }

    #[tokio::test]
    async fn isolation_logout_restart_session_and_pending_revocation() {
        let fake = Fake::new(false);
        let (service, _) = timed(fake.clone(), config());
        let a = login(&service, "a").await;
        let b = login(&service, "b").await;
        assert!(a.secret() != b.secret());
        assert_eq!(service.authenticate(b.secret()).unwrap().user_id(), "B");
        service.logout(a.secret()).unwrap();
        assert_eq!(service.authenticate(a.secret()), Err(AuthError::Rejected));
        assert!(service.authenticate(b.secret()).is_ok());
        let a = login(&service, "a").await;
        let pending = service.begin().unwrap();
        service.callback(pending.state(), "a").await.unwrap();
        service.revoke("T", "A").unwrap();
        assert_eq!(service.authenticate(a.secret()), Err(AuthError::Rejected));
        assert_eq!(
            service
                .complete(pending.state(), pending.browser_secret())
                .unwrap_err(),
            AuthError::Rejected
        );
        assert!(service.authenticate(b.secret()).is_ok());
        let restarted = LoginService::new(fake, config()).unwrap();
        assert_eq!(restarted.authenticate(b.secret()), Err(AuthError::Rejected));
    }

    #[tokio::test]
    async fn capacity_pruning_and_expiry_at_each_boundary() {
        let mut cfg = config();
        cfg.max_transactions = 1;
        cfg.max_sessions = 1;
        cfg.session_ttl = Duration::from_secs(10);
        let (service, elapsed) = timed(Fake::new(false), cfg);
        let start = service.begin().unwrap();
        assert_eq!(service.begin().unwrap_err(), AuthError::Capacity);
        elapsed.store(300, Ordering::SeqCst);
        assert_eq!(
            service.callback(start.state(), "a").await,
            Err(AuthError::Rejected)
        );
        let a = login(&service, "a").await;
        let start = service.begin().unwrap();
        service.callback(start.state(), "b").await.unwrap();
        assert_eq!(
            service
                .complete(start.state(), start.browser_secret())
                .unwrap_err(),
            AuthError::Capacity
        );
        assert_eq!(
            service
                .complete(start.state(), start.browser_secret())
                .unwrap_err(),
            AuthError::Rejected
        );
        elapsed.store(310, Ordering::SeqCst);
        assert_eq!(service.authenticate(a.secret()), Err(AuthError::Rejected));
        let start = service.begin().unwrap();
        service.callback(start.state(), "b").await.unwrap();
        elapsed.store(610, Ordering::SeqCst);
        assert_eq!(
            service
                .complete(start.state(), start.browser_secret())
                .unwrap_err(),
            AuthError::Rejected
        );
        assert_eq!(service.lock().unwrap().sessions.len(), 0);
        login(&service, "b").await;
    }

    #[tokio::test]
    async fn external_consumption_is_one_time_and_never_uses_the_memory_session_pool() {
        let mut cfg = config();
        cfg.max_sessions = 1;
        let (service, _) = timed(Fake::new(false), cfg);
        let memory = login(&service, "b").await;
        let start = service.begin().unwrap();
        assert_eq!(
            service.consume_verified(start.state(), start.browser_secret()),
            Err(AuthError::Rejected)
        );
        service.callback(start.state(), "a").await.unwrap();
        assert_eq!(
            service.consume_verified(start.state(), &"0".repeat(64)),
            Err(AuthError::Rejected)
        );
        let (identity, ttl) = service
            .consume_verified(start.state(), start.browser_secret())
            .unwrap();
        assert_eq!(identity.user_id(), "A");
        assert_eq!(ttl, config().session_ttl);
        assert_eq!(service.lock().unwrap().sessions.len(), 1);
        assert_eq!(
            service.authenticate(memory.secret()).unwrap().user_id(),
            "B"
        );
        assert_eq!(
            service.consume_verified(start.state(), start.browser_secret()),
            Err(AuthError::Rejected)
        );
        assert_eq!(
            service
                .complete(start.state(), start.browser_secret())
                .unwrap_err(),
            AuthError::Rejected
        );
        service.logout(memory.secret()).unwrap();
        let start = service.begin().unwrap();
        service.callback(start.state(), "a").await.unwrap();
        service
            .consume_verified(start.state(), start.browser_secret())
            .unwrap();
        assert!(service.lock().unwrap().sessions.is_empty());
        assert!(service.lock().unwrap().transactions.is_empty());
    }

    #[tokio::test]
    async fn external_consumption_checks_expiry_revocation_and_atomic_replay() {
        for revoked in [false, true] {
            let (service, elapsed) = timed(Fake::new(false), config());
            let start = service.begin().unwrap();
            service.callback(start.state(), "a").await.unwrap();
            if revoked {
                service.revoke("T", "A").unwrap();
            } else {
                elapsed.store(300, Ordering::SeqCst);
            }
            assert_eq!(
                service.consume_verified(start.state(), start.browser_secret()),
                Err(AuthError::Rejected)
            );
            assert!(service.lock().unwrap().sessions.is_empty());
        }
        let (service, _) = timed(Fake::new(false), config());
        let start = service.begin().unwrap();
        service.callback(start.state(), "a").await.unwrap();
        let results = std::thread::scope(|scope| {
            let a = scope.spawn(|| service.consume_verified(start.state(), start.browser_secret()));
            let b = scope.spawn(|| service.consume_verified(start.state(), start.browser_secret()));
            [a.join().unwrap(), b.join().unwrap()]
        });
        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        assert_eq!(
            results
                .iter()
                .filter(|result| **result == Err(AuthError::Rejected))
                .count(),
            1
        );
        assert!(service.lock().unwrap().sessions.is_empty());
    }

    #[tokio::test]
    async fn debug_is_redacted_and_secrets_are_independent() {
        let (service, _) = timed(Fake::new(false), config());
        let start = service.begin().unwrap();
        assert_eq!(start.state().len(), 64);
        assert_eq!(start.browser_secret().len(), 64);
        assert!(start.state() != start.browser_secret());
        assert_eq!(format!("{start:?}"), "LoginStart([redacted])");
        assert_eq!(format!("{service:?}"), "LoginService([redacted])");
        service.callback(start.state(), "a").await.unwrap();
        let session = service
            .complete(start.state(), start.browser_secret())
            .unwrap();
        assert!(session.secret() != start.browser_secret());
        assert_eq!(format!("{session:?}"), "LoginSession([redacted])");
        assert_eq!(
            format!("{:?}", session.identity()),
            "VerifiedSlackIdentity([redacted])"
        );
    }

    #[test]
    fn invalid_configuration_and_token_shape() {
        let mut cfg = config();
        cfg.max_transactions = 65;
        assert!(matches!(
            LoginService::new(Fake::new(false), cfg),
            Err(AuthError::Configuration)
        ));
        assert_eq!(token_key("malformed"), Err(AuthError::Rejected));
        assert_eq!(token_key(&"A".repeat(64)), Err(AuthError::Rejected));
    }

    #[test]
    fn two_hundred_users_can_be_explicitly_configured() {
        let config = LoginConfig {
            allowed_identities: (0..200)
                .map(|id| ("T_SYNTHETIC".into(), format!("U{id}")))
                .collect(),
            ..LoginConfig::default()
        };
        assert!(LoginService::new(Fake::new(false), config).is_ok());
    }
}
