//! PostgreSQL coverage for the public archive-sources collector state API.
//! The DB test is run only by the single WSL database owner.

use archive_adapters::PgStore;
use archive_core::{ImportSourcePageState, IngestPage, SlackTs, SourceKind};
use archive_sources::{
    BlockedReason, CollectorConfig, CollectorPersistenceError, CollectorPlan, CollectorState,
    CollectorStateStore, CollectorTarget, ImportMapping, ImportParser, ImportProvenance,
    WindowCompletion,
};
use sqlx::{PgPool, Row, postgres::PgPoolOptions};
use std::time::Duration;
use uuid::Uuid;

#[path = "../../../tests/support/db_guard.rs"]
mod db_guard;

const CURSOR_KEY: [u8; 32] = [83; 32];

#[tokio::test]
#[ignore = "requires the dedicated synthetic PostgreSQL databases; run on WSL only"]
async fn postgres_collector_state_persists_pending_windows_and_fences_stale_writers() {
    let owner_url = std::env::var("TEST_DATABASE_URL")
        .expect("TEST_DATABASE_URL must target the dedicated synthetic owner database");
    let app_url = std::env::var("TEST_APP_DATABASE_URL")
        .expect("TEST_APP_DATABASE_URL must target the dedicated synthetic app database");
    db_guard::assert_dedicated_test_databases(&owner_url, &app_url);
    let owner = PgPoolOptions::new()
        .max_connections(2)
        .connect(&owner_url)
        .await
        .expect("owner test database connection");
    PgStore::migrate(&owner).await.expect("owner migration");

    let (target, workspace_id) = seed_collector_target(&owner).await;
    let app = PgPoolOptions::new()
        .max_connections(4)
        .connect(&app_url)
        .await
        .expect("app test database connection");
    let mut store = PgStore::new(app, CURSOR_KEY.to_vec()).expect("synthetic cursor key");

    let session = store
        .acquire_collector_session(&target)
        .await
        .expect("first target-scoped session lease");
    let fence = session.fence();
    assert!(matches!(
        store.acquire_collector_session(&target).await,
        Err(archive_core::ArchiveError::Conflict)
    ));

    let config = CollectorConfig::new(Duration::from_secs(300), Duration::from_secs(600)).unwrap();
    let bootstrap = SlackTs::parse("1700000000.000001").unwrap();
    let now = SlackTs::parse("1700001800.000001").unwrap();
    let mut state = CollectorState::new(target.clone(), config.clone(), bootstrap.clone()).unwrap();
    let plan = state.plan_cycle(now.clone()).unwrap();
    let CollectorPlan::Run(window) = plan else {
        panic!("initial synthetic cycle must reserve a window")
    };

    // `persist` is the durable reservation step and must happen before the
    // caller performs any source request. Reload returns exactly the same
    // target-bound scope and bounds, even with a later caller clock.
    store
        .persist(&state, fence)
        .await
        .expect("persist reservation");
    let reloaded = store
        .load(&target, fence)
        .await
        .expect("load reserved state")
        .expect("state row exists");
    let resumed = reloaded.pending_window().expect("pending window retained");
    assert_eq!(resumed, &window);
    assert_eq!(resumed.oldest().as_str(), "1700000000.000001");
    assert_eq!(resumed.latest().as_str(), "1700001800.000001");
    assert_eq!(resumed.scope_key(), window.scope_key());

    let mapping = ImportMapping::single(
        target.workspace_id(),
        target.channel_id(),
        target.team_id(),
        target.slack_channel_id(),
    )
    .unwrap();
    let batch = ImportParser::default()
        .parse(
            b"[]",
            &mapping,
            SourceKind::History,
            ImportProvenance::new(
                "synthetic:collector-test",
                "2026-09-30T00:00:00Z",
                SourceKind::History,
            )
            .unwrap(),
        )
        .unwrap();
    let metadata = batch.metadata(&mapping).unwrap();
    let scope = archive_core::ImportScope::new(
        window.scope_key().to_owned(),
        target.team_id().to_owned(),
        target.slack_channel_id().to_owned(),
        "history",
        Some(window.oldest().clone()),
        Some(window.latest().clone()),
        None,
    )
    .unwrap();
    let page = IngestPage {
        workspace_id: target.workspace_id(),
        channel_id: target.channel_id(),
        checkpoint_key: window.scope_key().to_owned(),
        next_cursor: None,
        events: batch.events,
    };
    store
        .ingest_import_page_scoped_fenced(
            page,
            metadata,
            scope,
            ImportSourcePageState {
                enumeration_complete: true,
                source_limited: false,
                source_cursor: None,
                thread_parents: None,
                reactions: Vec::new(),
            },
            None,
            &target,
            fence,
        )
        .await
        .expect("fenced page commits under current lease");

    // Held or incomplete coverage is durable but cannot move the watermark.
    state
        .complete_success(
            &window,
            WindowCompletion {
                enumeration_complete: true,
                page_coverage_complete: true,
                held_records: 1,
                ..WindowCompletion::default()
            },
        )
        .unwrap();
    assert_eq!(state.blocked_reason(), Some(BlockedReason::HeldRecords));
    store
        .persist(&state, fence)
        .await
        .expect("persist blocked state");
    let blocked = store
        .load(&target, fence)
        .await
        .expect("load blocked state")
        .expect("state remains present");
    assert_eq!(blocked.watermark(), None);
    assert_eq!(blocked.pending_window(), Some(&window));
    assert_eq!(blocked.blocked_reason(), Some(BlockedReason::HeldRecords));

    // Explicit retry preserves the same window key. Only the complete report
    // advances the watermark and clears pending state.
    let mut retried = blocked;
    assert_eq!(retried.retry_blocked().unwrap(), window);
    store
        .persist(&retried, fence)
        .await
        .expect("persist retry gate");
    retried
        .complete_success(&window, WindowCompletion::complete())
        .unwrap();
    store
        .persist(&retried, fence)
        .await
        .expect("persist complete watermark");
    let completed = store
        .load(&target, fence)
        .await
        .expect("load completed state")
        .expect("completed state remains present");
    assert_eq!(completed.watermark(), Some(&now));
    assert_eq!(completed.pending_window(), None);

    // A later lease increments the persistent epoch. The old fence is rejected
    // by both reads and writes even though its serialized state is valid.
    session.release().await.expect("release target session");
    let replacement = store
        .acquire_collector_session(&target)
        .await
        .expect("replacement lease after release");
    let replacement_fence = replacement.fence();
    assert!(replacement.fence().epoch() > fence.epoch());
    assert!(matches!(
        store.load(&target, fence).await,
        Err(CollectorPersistenceError::StaleFence)
    ));
    let stale_mapping = ImportMapping::single(
        target.workspace_id(),
        target.channel_id(),
        target.team_id(),
        target.slack_channel_id(),
    )
    .unwrap();
    let stale_batch = ImportParser::default()
        .parse(
            b"[]",
            &stale_mapping,
            SourceKind::History,
            ImportProvenance::new(
                "synthetic:collector-test",
                "2026-09-30T00:00:01Z",
                SourceKind::History,
            )
            .unwrap(),
        )
        .unwrap();
    let stale_metadata = stale_batch.metadata(&stale_mapping).unwrap();
    let stale_scope = archive_core::ImportScope::new(
        window.scope_key().to_owned(),
        target.team_id().to_owned(),
        target.slack_channel_id().to_owned(),
        "history",
        Some(window.oldest().clone()),
        Some(window.latest().clone()),
        None,
    )
    .unwrap();
    let stale_page = IngestPage {
        workspace_id: target.workspace_id(),
        channel_id: target.channel_id(),
        checkpoint_key: window.scope_key().to_owned(),
        next_cursor: None,
        events: stale_batch.events,
    };
    assert!(matches!(
        store
            .ingest_import_page_scoped_fenced(
                stale_page,
                stale_metadata,
                stale_scope,
                ImportSourcePageState {
                    enumeration_complete: true,
                    source_limited: false,
                    source_cursor: None,
                    thread_parents: None,
                    reactions: Vec::new(),
                },
                None,
                &target,
                fence,
            )
            .await,
        Err(archive_core::ArchiveError::Conflict)
    ));
    replacement
        .release()
        .await
        .expect("release replacement session");

    // State JSON contains only the versioned collector plan/configuration.
    let row = sqlx::query(
        "SELECT state_json FROM collector_channel_state
         WHERE workspace_id = $1 AND channel_id = $2",
    )
    .bind(target.workspace_id())
    .bind(target.channel_id())
    .fetch_one(store.pool())
    .await
    .expect("read serialized state");
    let state_json: serde_json::Value = row.try_get("state_json").unwrap();
    for forbidden_key in ["body", "body_hash", "payload", "token", "url"] {
        assert!(state_json.get(forbidden_key).is_none());
    }

    // Application code cannot erase the durable fencing/state row.
    assert!(
        sqlx::query(
            "DELETE FROM collector_channel_state WHERE workspace_id = $1 AND channel_id = $2",
        )
        .bind(target.workspace_id())
        .bind(target.channel_id())
        .execute(store.pool())
        .await
        .is_err()
    );

    // Disabling a target invalidates both durable state access and new
    // collector sessions; it cannot resume an old watermark while disabled.
    sqlx::query(
        "UPDATE collection_targets SET enabled = false
         WHERE workspace_id = $1 AND channel_id = $2",
    )
    .bind(target.workspace_id())
    .bind(target.channel_id())
    .execute(&owner)
    .await
    .expect("disable synthetic collector target");
    assert!(matches!(
        store.load(&target, replacement_fence).await,
        Err(CollectorPersistenceError::Conflict)
    ));
    assert!(matches!(
        store.persist(&state, replacement_fence).await,
        Err(CollectorPersistenceError::Conflict)
    ));
    assert!(matches!(
        store.acquire_collector_session(&target).await,
        Err(archive_core::ArchiveError::NotFound)
    ));
    sqlx::query(
        "UPDATE collection_targets SET enabled = true
         WHERE workspace_id = $1 AND channel_id = $2",
    )
    .bind(target.workspace_id())
    .bind(target.channel_id())
    .execute(&owner)
    .await
    .expect("restore synthetic collector target before cleanup");

    sqlx::query("DELETE FROM workspaces WHERE id = $1")
        .bind(workspace_id)
        .execute(&owner)
        .await
        .expect("cleanup synthetic collector target");
}

/// The cause of the 2026-11-06 trial with no successful observation: a state
/// row stores the period it was saved under, and a build with another period
/// refuses to load it.  Rewriting that one value, as the schedule migration
/// does, lets the build resume the pending 48-hour window unchanged.
#[tokio::test]
#[ignore = "requires the dedicated synthetic PostgreSQL databases; run on WSL only"]
async fn postgres_collector_state_of_the_48h_period_loads_once_its_period_is_rewritten() {
    let owner_url = std::env::var("TEST_DATABASE_URL")
        .expect("TEST_DATABASE_URL must target the dedicated synthetic owner database");
    let app_url = std::env::var("TEST_APP_DATABASE_URL")
        .expect("TEST_APP_DATABASE_URL must target the dedicated synthetic app database");
    db_guard::assert_dedicated_test_databases(&owner_url, &app_url);
    let owner = PgPoolOptions::new()
        .max_connections(2)
        .connect(&owner_url)
        .await
        .expect("owner test database connection");
    PgStore::migrate(&owner).await.expect("owner migration");
    let (target, workspace_id) = seed_collector_target(&owner).await;
    let app = PgPoolOptions::new()
        .max_connections(4)
        .connect(&app_url)
        .await
        .expect("app test database connection");
    let mut store = PgStore::new(app, CURSOR_KEY.to_vec()).expect("synthetic cursor key");
    let session = store
        .acquire_collector_session(&target)
        .await
        .expect("target-scoped session lease");
    let fence = session.fence();

    let hour = 3_600_i64;
    let at = |seconds: i64| SlackTs::parse(&format!("{}.000001", 1_700_000_000 + seconds)).unwrap();
    let config = CollectorConfig::public_schedule(Duration::from_secs(300)).unwrap();
    let mut state = CollectorState::new(target.clone(), config, at(0)).unwrap();
    state
        .plan_scheduled_observation(at(0), at(96 * hour), at(96 * hour))
        .unwrap();
    store.persist(&state, fence).await.expect("persist");

    // The row as the 48-hour build saved it: its period, and a pending
    // observation window 48 hours wide.  The scope key of a window depends
    // only on the target and the bounds.
    let mut legacy = CollectorState::new(
        target.clone(),
        CollectorConfig::new(Duration::from_secs(300), Duration::from_secs(600)).unwrap(),
        at(0),
    )
    .unwrap();
    let CollectorPlan::Run(bounds) = legacy.plan_cycle(at(48 * hour)).unwrap() else {
        panic!("synthetic bounds")
    };
    let pending = serde_json::json!({
        "oldest": bounds.oldest().as_str(),
        "latest": bounds.latest().as_str(),
        "scope_key": format!("observation-{}", bounds.scope_key()),
        "observation": true,
        "reconciliation": false
    });
    let rewrite_period = async |micros: i64| {
        let rows = sqlx::query(
            "UPDATE collector_channel_state
             SET state_json = jsonb_set(state_json, '{config,interval_micros}', to_jsonb($2::bigint))
             WHERE workspace_id = $1",
        )
        .bind(workspace_id)
        .bind(micros)
        .execute(&owner)
        .await
        .expect("synthetic period rewrite")
        .rows_affected();
        assert_eq!(rows, 1);
    };
    sqlx::query(
        "UPDATE collector_channel_state
         SET state_json = jsonb_set(state_json, '{observation,pending}', $2)
         WHERE workspace_id = $1",
    )
    .bind(workspace_id)
    .bind(&pending)
    .execute(&owner)
    .await
    .expect("synthetic 48-hour pending window");
    rewrite_period(172_800_000_000).await;
    assert!(matches!(
        store.load(&target, fence).await,
        Err(CollectorPersistenceError::InvalidState)
    ));

    rewrite_period(14_400_000_000).await;
    let mut migrated = store
        .load(&target, fence)
        .await
        .expect("load after the rewrite")
        .expect("state row exists");
    let kept = migrated
        .observation_pending()
        .expect("pending window kept")
        .clone();
    assert_eq!(serde_json::to_value(&kept).unwrap(), pending);
    let CollectorPlan::Run(resumed) = migrated
        .plan_scheduled_observation(at(0), at(97 * hour), at(96 * hour))
        .unwrap()
    else {
        panic!("the 48-hour window resumes")
    };
    assert_eq!(resumed, kept);
    migrated
        .complete_observation(
            &resumed,
            WindowCompletion {
                enumeration_complete: true,
                page_integrity_complete: true,
                page_coverage_complete: true,
                ..Default::default()
            },
        )
        .unwrap();
    store
        .persist(&migrated, fence)
        .await
        .expect("persist after completion");
    let CollectorPlan::Run(next) = migrated
        .plan_scheduled_observation(at(0), at(97 * hour), at(96 * hour))
        .unwrap()
    else {
        panic!("the next window")
    };
    assert_eq!(next.latest(), &at(52 * hour));
    assert_eq!(next.oldest(), &at(48 * hour - 300));
    drop(session);
}

async fn seed_collector_target(owner: &PgPool) -> (CollectorTarget, Uuid) {
    let workspace_id = Uuid::new_v4();
    let channel_id = Uuid::new_v4();
    let suffix = Uuid::new_v4().simple().to_string();
    let team_id = format!("T_COLLECT_{suffix}");
    let source_channel_id = format!("C_COLLECT_{suffix}");

    sqlx::query("INSERT INTO workspaces (id, slack_team_id, display_name, state) VALUES ($1, $2, 'synthetic collector test', 'enabled')")
        .bind(workspace_id)
        .bind(&team_id)
        .execute(owner)
        .await
        .expect("seed synthetic workspace");
    sqlx::query("INSERT INTO channels (id, workspace_id, slack_channel_id, name, kind, archived, collected) VALUES ($1, $2, $3, 'collector-test', 'public', false, true)")
        .bind(channel_id)
        .bind(workspace_id)
        .bind(&source_channel_id)
        .execute(owner)
        .await
        .expect("seed synthetic channel");
    sqlx::query("INSERT INTO collection_targets (workspace_id, channel_id, approved_scope, enabled) VALUES ($1, $2, 'messages', true)")
        .bind(workspace_id)
        .bind(channel_id)
        .execute(owner)
        .await
        .expect("seed enabled collection target");
    (
        CollectorTarget::new(workspace_id, channel_id, team_id, source_channel_id).unwrap(),
        workspace_id,
    )
}
