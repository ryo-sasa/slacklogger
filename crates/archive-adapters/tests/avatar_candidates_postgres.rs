//! Synthetic PostgreSQL checks for the workspace-wide avatar candidate rules
//! (avatar configuration version 3) and the single-channel rules kept for
//! versions 1/2.
//!
//! Ignored by default. Run only against the dedicated migrated test database
//! that `tests/support/db_guard.rs` admits (SLACKLOGGER_MODE=d0, owner and app
//! URLs in TEST_DATABASE_URL and TEST_APP_DATABASE_URL). The isolated WSL
//! fixture instead sets SLACKLOGGER_D0_ISOLATED_AVATAR_CANDIDATES_TEST=1 and
//! uses the namespace proof of `apps/slacklogger/tests/support/d0_isolation.rs`
//! on the fixture's loopback database. The migrations must already be applied
//! by the owner. A skipped (ignored) run is not evidence that the database
//! behaves as described.

use archive_adapters::avatars::{
    self, AvatarImage, RETRY_NO_IMAGE_SECONDS, RETRY_TRANSIENT_SECONDS,
};
use sqlx::{
    PgPool, Row,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use std::str::FromStr;
use uuid::Uuid;

#[path = "../../../tests/support/db_guard.rs"]
mod db_guard;

#[path = "../../../apps/slacklogger/tests/support/d0_isolation.rs"]
mod d0_isolation;

/// Admits the owner/app pair. The fixture lane is taken only when its explicit
/// gate is set; every other run keeps the shared db_guard admission unchanged.
fn admit_databases(owner_url: &str, app_url: &str) {
    if std::env::var("SLACKLOGGER_D0_ISOLATED_AVATAR_CANDIDATES_TEST").is_err() {
        db_guard::assert_dedicated_test_databases(owner_url, app_url);
        return;
    }
    assert_eq!(
        std::env::var("SLACKLOGGER_MODE").ok().as_deref(),
        Some("d0"),
        "D0 only"
    );
    assert_eq!(
        std::env::var("SLACKLOGGER_D0_ISOLATED_AVATAR_CANDIDATES_TEST")
            .ok()
            .as_deref(),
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

const SYNTHETIC_GIF: &[u8] =
    b"GIF89a\x01\0\x01\0\x80\0\0\0\0\0\xff\xff\xff\x2c\0\0\0\0\x01\0\x01\0\0\x02\x02\x44\x01\0\x3b";

/// Synthetic 1x1 GIF plus a marker byte at offset 13, giving a distinct image.
fn synthetic_image(marker: u8) -> AvatarImage {
    let mut bytes = SYNTHETIC_GIF.to_vec();
    bytes[13] = marker;
    AvatarImage::new("image/gif", bytes).expect("synthetic image")
}

/// Non-login role that the candidate queries run as. The migrations give the
/// broad legacy `slacklogger_app` role table-wide rights, so the refresher is
/// modelled by a separate role holding only the column grants below.
const REFRESHER: &str = "slacklogger_avatar_refresher_test";

struct Owner(PgPool);
struct App(PgPool);

async fn connect() -> (Owner, App) {
    let owner_url = std::env::var("TEST_DATABASE_URL")
        .expect("TEST_DATABASE_URL must point to the disposable synthetic owner database");
    let app_url = std::env::var("TEST_APP_DATABASE_URL")
        .expect("TEST_APP_DATABASE_URL must point to the disposable synthetic app database");
    // The app URL is validated with the owner URL; the app role itself is not used
    // because the legacy migration grants it table-wide rights.
    admit_databases(&owner_url, &app_url);
    let owner = PgPoolOptions::new()
        .max_connections(4)
        .connect(&owner_url)
        .await
        .expect("owner database connection");
    // Every pooled connection of the refresher pool switches to the restricted
    // role. The pool connects lazily, so the role must be granted first.
    let refresher = PgPoolOptions::new()
        .max_connections(4)
        .after_connect(|connection, _meta| {
            Box::pin(async move {
                sqlx::query(&format!("SET ROLE {REFRESHER}"))
                    .execute(connection)
                    .await?;
                Ok(())
            })
        })
        .connect_lazy(&owner_url)
        .expect("refresher pool configuration");
    (Owner(owner), App(refresher))
}

/// Recreates the refresher role with exactly the column grants that the version
/// 3 queries and the store need. A table-level REVOKE clears previous column grants.
async fn grant_refresher(owner: &PgPool, role: &str) {
    sqlx::query(
        "DO $$ BEGIN
           IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'slacklogger_avatar_refresher_test') THEN
             CREATE ROLE slacklogger_avatar_refresher_test NOLOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOBYPASSRLS;
           END IF;
         END $$",
    )
    .execute(owner)
    .await
    .expect("refresher role");
    for statement in [
        format!("REVOKE ALL ON ALL TABLES IN SCHEMA public FROM {role}"),
        format!("REVOKE ALL ON SCHEMA public FROM {role}"),
        format!("GRANT USAGE ON SCHEMA public TO {role}"),
        format!("GRANT SELECT (id, slack_team_id, state) ON workspaces TO {role}"),
        format!(
            "GRANT SELECT (workspace_id, id, slack_channel_id, collected, kind) ON channels TO {role}"
        ),
        format!("GRANT SELECT (workspace_id, channel_id, enabled) ON collection_targets TO {role}"),
        format!(
            "GRANT SELECT (workspace_id, slack_user_id, deleted, bot_id, avatar_bytes, avatar_fetched_at, avatar_retry_after) ON slack_users TO {role}"
        ),
        format!(
            "GRANT SELECT (workspace_id, channel_id, author_slack_user_id, state, source_team_id, source_channel_id, source_ts, created_at) ON messages TO {role}"
        ),
        format!(
            "GRANT SELECT (workspace_id, channel_id, source_ts) ON deletion_tombstones TO {role}"
        ),
        format!(
            "GRANT UPDATE (avatar_content_type, avatar_bytes, avatar_fetched_at, avatar_retry_after) ON slack_users TO {role}"
        ),
    ] {
        sqlx::query(&statement)
            .execute(owner)
            .await
            .expect("grant refresher column");
    }
}

async fn seed_workspace(owner: &PgPool, id: Uuid, team: &str, state: &str) {
    sqlx::query(
        "INSERT INTO workspaces (id, slack_team_id, display_name, state) VALUES ($1, $2, $2, $3)",
    )
    .bind(id)
    .bind(team)
    .bind(state)
    .execute(owner)
    .await
    .expect("workspace");
}

async fn seed_channel(
    owner: &PgPool,
    workspace: Uuid,
    slack_channel_id: &str,
    kind: &str,
    collected: bool,
    enabled: bool,
) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO channels (id, workspace_id, slack_channel_id, name, kind, collected)
         VALUES ($1, $2, $3, $3, $4, $5)",
    )
    .bind(id)
    .bind(workspace)
    .bind(slack_channel_id)
    .bind(kind)
    .bind(collected)
    .execute(owner)
    .await
    .expect("channel");
    sqlx::query(
        "INSERT INTO collection_targets (workspace_id, channel_id, enabled) VALUES ($1, $2, $3)",
    )
    .bind(workspace)
    .bind(id)
    .bind(enabled)
    .execute(owner)
    .await
    .expect("collection target");
    id
}

async fn seed_user(owner: &PgPool, workspace: Uuid, slack_user_id: &str) {
    sqlx::query(
        "INSERT INTO slack_users (workspace_id, slack_user_id, display_name) VALUES ($1, $2, $2)",
    )
    .bind(workspace)
    .bind(slack_user_id)
    .execute(owner)
    .await
    .expect("slack user");
}

async fn set_user_flags(
    owner: &PgPool,
    workspace: Uuid,
    slack_user_id: &str,
    deleted: bool,
    bot: Option<&str>,
) {
    sqlx::query("UPDATE slack_users SET deleted = $3, bot_id = $4 WHERE workspace_id = $1 AND slack_user_id = $2")
        .bind(workspace)
        .bind(slack_user_id)
        .bind(deleted)
        .bind(bot)
        .execute(owner)
        .await
        .expect("user flags");
}

/// Stores a synthetic cached image that was fetched `age_seconds` ago.
async fn set_cached(owner: &PgPool, workspace: Uuid, slack_user_id: &str, age_seconds: i64) {
    let image = synthetic_image(7);
    sqlx::query(
        "UPDATE slack_users
         SET avatar_content_type = 'image/gif', avatar_bytes = $3,
             avatar_fetched_at = now() - ($4::bigint * interval '1 second')
         WHERE workspace_id = $1 AND slack_user_id = $2",
    )
    .bind(workspace)
    .bind(slack_user_id)
    .bind(&image.bytes)
    .bind(age_seconds)
    .execute(owner)
    .await
    .expect("cached avatar");
}

/// Sets avatar_retry_after to now plus `offset_seconds` (negative means past).
async fn set_retry(owner: &PgPool, workspace: Uuid, slack_user_id: &str, offset_seconds: i64) {
    sqlx::query(
        "UPDATE slack_users SET avatar_retry_after = now() + ($3::bigint * interval '1 second')
         WHERE workspace_id = $1 AND slack_user_id = $2",
    )
    .bind(workspace)
    .bind(slack_user_id)
    .bind(offset_seconds)
    .execute(owner)
    .await
    .expect("retry marker");
}

#[allow(clippy::too_many_arguments)]
async fn seed_message(
    owner: &PgPool,
    seq: &mut u64,
    (workspace, team): (Uuid, &str),
    channel: Uuid,
    source_channel_id: &str,
    author: &str,
    age_seconds: i64,
    state: &str,
) -> String {
    *seq += 1;
    let source_ts_micros = 1_700_000_000_000_000_i64 + *seq as i64;
    let source_ts = format!(
        "{}.{:06}",
        source_ts_micros / 1_000_000,
        source_ts_micros % 1_000_000
    );
    sqlx::query(
        "INSERT INTO messages (id, workspace_id, channel_id, source_team_id, source_channel_id,
            source_ts, source_ts_micros, author_slack_user_id, body_text, state,
            content_version, source_version_micros, content_hash, created_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 'synthetic body', $9, $6, $7, $10,
            now() - ($11::bigint * interval '1 second'))",
    )
    .bind(Uuid::new_v4())
    .bind(workspace)
    .bind(channel)
    .bind(team)
    .bind(source_channel_id)
    .bind(&source_ts)
    .bind(source_ts_micros)
    .bind(author)
    .bind(state)
    .bind(vec![0_u8; 32])
    .bind(age_seconds)
    .execute(owner)
    .await
    .expect("message");
    source_ts
}

async fn ids(pool: &PgPool, workspace: Uuid, team: &str, limit: u32) -> Vec<String> {
    avatars::workspace_candidates(pool, workspace, team, limit)
        .await
        .expect("workspace candidates")
}

async fn cached_bytes_present(owner: &PgPool, workspace: Uuid, slack_user_id: &str) -> bool {
    sqlx::query_scalar::<_, bool>(
        "SELECT avatar_bytes IS NOT NULL FROM slack_users WHERE workspace_id = $1 AND slack_user_id = $2",
    )
    .bind(workspace)
    .bind(slack_user_id)
    .fetch_one(owner)
    .await
    .expect("cache state")
}

async fn retry_is_null(owner: &PgPool, workspace: Uuid, slack_user_id: &str) -> bool {
    sqlx::query_scalar::<_, bool>(
        "SELECT avatar_retry_after IS NULL FROM slack_users WHERE workspace_id = $1 AND slack_user_id = $2",
    )
    .bind(workspace)
    .bind(slack_user_id)
    .fetch_one(owner)
    .await
    .expect("retry state")
}

#[tokio::test]
#[ignore = "requires the dedicated migrated synthetic PostgreSQL owner/app databases; run with --ignored and SLACKLOGGER_MODE=d0"]
async fn workspace_candidate_rules_follow_the_version_three_policy() {
    let (Owner(owner), App(app)) = connect().await;
    let suffix = Uuid::new_v4().simple().to_string();
    grant_refresher(&owner, REFRESHER).await;

    let workspace = Uuid::new_v4();
    let team = format!("TAVCAND{}", &suffix[..8]);
    seed_workspace(&owner, workspace, &team, "enabled").await;
    let other_workspace = Uuid::new_v4();
    let other_team = format!("TAVOTHER{}", &suffix[..8]);
    seed_workspace(&owner, other_workspace, &other_team, "enabled").await;
    let disabled_workspace = Uuid::new_v4();
    let disabled_team = format!("TAVDIS{}", &suffix[..8]);
    seed_workspace(&owner, disabled_workspace, &disabled_team, "disabled").await;

    let channel_a = seed_channel(&owner, workspace, "CAVA01", "public", true, true).await;
    let channel_b = seed_channel(&owner, workspace, "CAVB01", "public", true, false).await;
    let channel_c = seed_channel(&owner, workspace, "CAVC01", "public", false, true).await;
    let channel_unknown = seed_channel(&owner, workspace, "CAVU01", "unknown", true, true).await;
    let other_channel = seed_channel(&owner, other_workspace, "CAVO01", "public", true, true).await;
    let disabled_channel =
        seed_channel(&owner, disabled_workspace, "CAVD01", "public", true, true).await;
    let mut seq: u64 = 0;

    // Unsaved, eligible authors. Ages are seconds before now.
    for user in [
        "UAVRECENT",
        "UAVTWO",
        "UAVOLDER",
        "UAVPASTRETRY",
        "UAVSTALE",
    ] {
        seed_user(&owner, workspace, user).await;
    }
    seed_message(
        &owner,
        &mut seq,
        (workspace, &team),
        channel_a,
        "CAVA01",
        "UAVRECENT",
        3600,
        "visible",
    )
    .await;
    seed_message(
        &owner,
        &mut seq,
        (workspace, &team),
        channel_a,
        "CAVA01",
        "UAVTWO",
        7200,
        "visible",
    )
    .await;
    seed_message(
        &owner,
        &mut seq,
        (workspace, &team),
        channel_b,
        "CAVB01",
        "UAVTWO",
        600,
        "visible",
    )
    .await;
    seed_message(
        &owner,
        &mut seq,
        (workspace, &team),
        channel_a,
        "CAVA01",
        "UAVOLDER",
        10800,
        "visible",
    )
    .await;
    seed_message(
        &owner,
        &mut seq,
        (workspace, &team),
        channel_a,
        "CAVA01",
        "UAVPASTRETRY",
        14400,
        "visible",
    )
    .await;
    set_retry(&owner, workspace, "UAVPASTRETRY", -60).await;
    // Saved two days ago: stale, so eligible, but after every unsaved author.
    seed_message(
        &owner,
        &mut seq,
        (workspace, &team),
        channel_a,
        "CAVA01",
        "UAVSTALE",
        3600,
        "visible",
    )
    .await;
    set_cached(&owner, workspace, "UAVSTALE", 172_800).await;

    // Excluded authors.
    for user in [
        "UAVRETRYFUTURE",
        "UAVFRESH",
        "UAVDELETED",
        "UAVBOT",
        "UAVONLYDISABLED",
        "UAVONLYUNCOLLECTED",
        "UAVONLYUNKNOWN",
        "UAVTOMBSTONED",
        "UAVNOTVISIBLE",
    ] {
        seed_user(&owner, workspace, user).await;
    }
    seed_message(
        &owner,
        &mut seq,
        (workspace, &team),
        channel_a,
        "CAVA01",
        "UAVRETRYFUTURE",
        3600,
        "visible",
    )
    .await;
    set_retry(&owner, workspace, "UAVRETRYFUTURE", 3600).await;
    seed_message(
        &owner,
        &mut seq,
        (workspace, &team),
        channel_a,
        "CAVA01",
        "UAVFRESH",
        3600,
        "visible",
    )
    .await;
    set_cached(&owner, workspace, "UAVFRESH", 3600).await;
    seed_message(
        &owner,
        &mut seq,
        (workspace, &team),
        channel_a,
        "CAVA01",
        "UAVDELETED",
        3600,
        "visible",
    )
    .await;
    set_user_flags(&owner, workspace, "UAVDELETED", true, None).await;
    seed_message(
        &owner,
        &mut seq,
        (workspace, &team),
        channel_a,
        "CAVA01",
        "UAVBOT",
        3600,
        "visible",
    )
    .await;
    set_user_flags(&owner, workspace, "UAVBOT", false, Some("BSYNTHETIC")).await;
    seed_message(
        &owner,
        &mut seq,
        (workspace, &team),
        channel_b,
        "CAVB01",
        "UAVONLYDISABLED",
        3600,
        "visible",
    )
    .await;
    seed_message(
        &owner,
        &mut seq,
        (workspace, &team),
        channel_c,
        "CAVC01",
        "UAVONLYUNCOLLECTED",
        3600,
        "visible",
    )
    .await;
    seed_message(
        &owner,
        &mut seq,
        (workspace, &team),
        channel_unknown,
        "CAVU01",
        "UAVONLYUNKNOWN",
        3600,
        "visible",
    )
    .await;
    let tombstoned = seed_message(
        &owner,
        &mut seq,
        (workspace, &team),
        channel_a,
        "CAVA01",
        "UAVTOMBSTONED",
        3600,
        "visible",
    )
    .await;
    sqlx::query(
        "INSERT INTO deletion_tombstones (workspace_id, channel_id, source_ts, deleted_version, deleted_version_micros)
         VALUES ($1, $2, $3, $3, 1)",
    )
    .bind(workspace)
    .bind(channel_a)
    .bind(&tombstoned)
    .execute(&owner)
    .await
    .expect("tombstone");
    seed_message(
        &owner,
        &mut seq,
        (workspace, &team),
        channel_a,
        "CAVA01",
        "UAVNOTVISIBLE",
        3600,
        "deleted",
    )
    .await;

    // Another workspace must not leak into this one.
    seed_user(&owner, other_workspace, "UAVOTHERWS").await;
    seed_message(
        &owner,
        &mut seq,
        (other_workspace, &other_team),
        other_channel,
        "CAVO01",
        "UAVOTHERWS",
        3600,
        "visible",
    )
    .await;
    seed_user(&owner, disabled_workspace, "UAVDISABLEDWS").await;
    seed_message(
        &owner,
        &mut seq,
        (disabled_workspace, &disabled_team),
        disabled_channel,
        "CAVD01",
        "UAVDISABLEDWS",
        3600,
        "visible",
    )
    .await;

    // Ordering: unsaved first, most recent post first; then stale saved authors.
    let expected = [
        "UAVRECENT",
        "UAVTWO",
        "UAVOLDER",
        "UAVPASTRETRY",
        "UAVSTALE",
    ];
    assert_eq!(ids(&app, workspace, &team, 100).await, expected);
    assert_eq!(
        ids(&app, workspace, &team, 2).await,
        ["UAVRECENT", "UAVTWO"]
    );
    assert_eq!(
        ids(&app, other_workspace, &other_team, 100).await,
        ["UAVOTHERWS"]
    );
    assert!(
        ids(&app, disabled_workspace, &disabled_team, 100)
            .await
            .is_empty()
    );
    assert!(
        ids(&app, workspace, "TAVWRONGTEAM", 100).await.is_empty(),
        "a team mismatch must not select the workspace"
    );

    // Single-author recheck agrees with the list.
    for user in expected {
        assert!(
            avatars::is_workspace_candidate(&app, workspace, &team, user)
                .await
                .expect("recheck"),
            "{user} should still be a candidate"
        );
    }
    for user in [
        "UAVRETRYFUTURE",
        "UAVFRESH",
        "UAVDELETED",
        "UAVBOT",
        "UAVONLYDISABLED",
        "UAVONLYUNCOLLECTED",
        "UAVONLYUNKNOWN",
        "UAVTOMBSTONED",
        "UAVNOTVISIBLE",
        "UAVOTHERWS",
    ] {
        assert!(
            !avatars::is_workspace_candidate(&app, workspace, &team, user)
                .await
                .expect("recheck"),
            "{user} should not be a candidate"
        );
    }

    // Limits outside 1..=200 are refused before any query.
    assert!(
        avatars::workspace_candidates(&app, workspace, &team, 0)
            .await
            .is_err()
    );
    assert!(
        avatars::workspace_candidates(&app, workspace, &team, 201)
            .await
            .is_err()
    );

    // Storing: only an author still in scope is written; a success clears the retry marker.
    assert!(
        !avatars::store_workspace_avatar(&app, workspace, &team, "UAVDELETED", &synthetic_image(1))
            .await
            .expect("store deleted")
    );
    assert!(
        !avatars::store_workspace_avatar(
            &app,
            workspace,
            &team,
            "UAVONLYDISABLED",
            &synthetic_image(1)
        )
        .await
        .expect("store disabled-only")
    );
    assert!(!cached_bytes_present(&owner, workspace, "UAVONLYDISABLED").await);
    assert!(!retry_is_null(&owner, workspace, "UAVPASTRETRY").await);
    assert!(
        avatars::store_workspace_avatar(
            &app,
            workspace,
            &team,
            "UAVPASTRETRY",
            &synthetic_image(2)
        )
        .await
        .expect("store past retry")
    );
    assert!(cached_bytes_present(&owner, workspace, "UAVPASTRETRY").await);
    assert!(retry_is_null(&owner, workspace, "UAVPASTRETRY").await);
    assert!(
        !ids(&app, workspace, &team, 100)
            .await
            .contains(&"UAVPASTRETRY".to_string())
    );

    // Failure suppression: the author drops out until the period passes.
    assert_eq!(
        ids(&app, workspace, &team, 100).await,
        ["UAVRECENT", "UAVTWO", "UAVOLDER", "UAVSTALE"]
    );
    avatars::suppress_avatar_retry(&app, workspace, "UAVOLDER", RETRY_TRANSIENT_SECONDS)
        .await
        .expect("suppress transient");
    assert_eq!(
        ids(&app, workspace, &team, 100).await,
        ["UAVRECENT", "UAVTWO", "UAVSTALE"]
    );
    avatars::suppress_avatar_retry(&app, workspace, "UAVRECENT", RETRY_NO_IMAGE_SECONDS)
        .await
        .expect("suppress no image");
    assert_eq!(
        ids(&app, workspace, &team, 100).await,
        ["UAVTWO", "UAVSTALE"]
    );

    // The version 1/2 single-channel query keeps its scope and tombstone rule.
    let channel_list = avatars::candidates(&app, workspace, channel_a, &team, 200)
        .await
        .expect("channel candidates");
    assert!(channel_list.contains(&"UAVTWO".to_string()));
    assert!(!channel_list.contains(&"UAVONLYDISABLED".to_string()));
    assert!(!channel_list.contains(&"UAVONLYUNCOLLECTED".to_string()));
    assert!(!channel_list.contains(&"UAVONLYUNKNOWN".to_string()));
    assert!(!channel_list.contains(&"UAVTOMBSTONED".to_string()));

    let stored = avatars::store_avatar(
        &app,
        workspace,
        channel_a,
        &team,
        "UAVTWO",
        &synthetic_image(3),
    )
    .await
    .expect("channel store");
    assert!(
        stored,
        "channel mode store should still succeed for an in-scope author"
    );
    assert!(retry_is_null(&owner, workspace, "UAVTWO").await);

    // The workspace list now omits the stored author as well.
    assert_eq!(ids(&app, workspace, &team, 100).await, ["UAVSTALE"]);
    let fresh = sqlx::query("SELECT avatar_retry_after IS NULL AS clear FROM slack_users WHERE workspace_id = $1 AND slack_user_id = 'UAVSTALE'")
        .bind(workspace)
        .fetch_one(&owner)
        .await
        .expect("stale author");
    assert!(fresh.get::<bool, _>("clear"));
}
