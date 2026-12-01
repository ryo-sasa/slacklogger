//! Synthetic-only PostgreSQL regressions for unified D0 retention.

use archive_adapters::{
    D0SyntheticRetentionPolicy, PgStore, PurgeStatus, apply_d0_synthetic_retention,
    attachments::{FileObjectFacts, HoldReason, NewFileObject, ObjectOrigin},
};
use archive_core::{
    ApplyOutcome, Change, IngestEvent, SlackTs, SourceKey, SourceKind, SyntheticFixture,
};
use chrono::{DateTime, Duration, Utc};
use sqlx::{PgPool, Row, postgres::PgPoolOptions};
use uuid::Uuid;

#[path = "../../../tests/support/db_guard.rs"]
mod db_guard;

const CURSOR_KEY: [u8; 32] = [73; 32];
const WORKSPACE_A: Uuid = Uuid::from_u128(0x1111_1111_1111_4111_8111_1111_1111_1111);
const WORKSPACE_B: Uuid = Uuid::from_u128(0x9999_9999_9999_4999_8999_9999_9999_9999);
const CHANNEL_A: Uuid = Uuid::from_u128(0x2222_2222_2222_4222_8222_2222_2222_2222);
const CHANNEL_B: Uuid = Uuid::from_u128(0x8888_8888_8888_4888_8888_8888_8888_8888);
const EARLY_DELETED_TS: &str = "1700000000.000001";
const FIXTURE_TS: &str = "1700000005.000001";
const FILE_FIXTURE_TS: &str = "1700000004.000001";
const OUT_OF_SCOPE_TS: &str = "1700001000.000001";

#[test]
fn retention_policy_rejects_independent_raw_or_revision_ttls() {
    let as_of = DateTime::<Utc>::from_timestamp(1_700_000_000, 0).expect("synthetic timestamp");
    assert!(
        D0SyntheticRetentionPolicy::new(
            as_of,
            Duration::days(30),
            Duration::days(30),
            Duration::days(30),
        )
        .is_ok()
    );
    let raw_ttl_error = D0SyntheticRetentionPolicy::new(
        as_of,
        Duration::days(30),
        Duration::days(7),
        Duration::days(30),
    )
    .unwrap_err();
    assert_eq!(raw_ttl_error.code(), "independent_d0_retention_unsupported");
    let revision_ttl_error = D0SyntheticRetentionPolicy::new(
        as_of,
        Duration::days(30),
        Duration::days(30),
        Duration::days(60),
    )
    .unwrap_err();
    assert_eq!(
        revision_ttl_error.code(),
        "independent_d0_retention_unsupported"
    );
    assert!(
        D0SyntheticRetentionPolicy::new(
            as_of,
            Duration::seconds(-1),
            Duration::seconds(-1),
            Duration::seconds(-1),
        )
        .is_err()
    );
}

#[tokio::test]
#[ignore = "requires the dedicated synthetic PostgreSQL databases; run on WSL only"]
async fn postgres_unified_retention_uses_delete_queue_and_preserves_fences() {
    let owner_url = std::env::var("TEST_DATABASE_URL")
        .expect("TEST_DATABASE_URL must target the dedicated synthetic owner database");
    let app_url = std::env::var("TEST_APP_DATABASE_URL")
        .expect("TEST_APP_DATABASE_URL must target the dedicated synthetic app database");
    db_guard::assert_dedicated_test_databases(&owner_url, &app_url);
    let owner = PgPoolOptions::new()
        .max_connections(4)
        .connect(&owner_url)
        .await
        .expect("owner test database connection");
    PgStore::migrate(&owner).await.expect("owner migration");
    seed_targets(&owner).await;
    reset_message(&owner, WORKSPACE_A, CHANNEL_A, EARLY_DELETED_TS).await;
    reset_message(&owner, WORKSPACE_A, CHANNEL_A, FIXTURE_TS).await;
    reset_message(&owner, WORKSPACE_A, CHANNEL_A, OUT_OF_SCOPE_TS).await;

    let app = PgPoolOptions::new()
        .max_connections(4)
        .connect(&app_url)
        .await
        .expect("app test database connection");
    let store = PgStore::new(app, CURSOR_KEY.to_vec()).expect("synthetic cursor key");

    // A source deleted before message-age expiry has a future tombstone gate.
    // The retention pass must leave its raw event payload and revision alone.
    assert_eq!(
        store
            .apply_event(event(
                WORKSPACE_A,
                "retention-early-upsert",
                "T_SYN_A",
                "C_SYN_A",
                EARLY_DELETED_TS,
                "1700000001.000001",
                upsert("synthetic early delete", "U_SYN_A"),
            ))
            .await
            .unwrap(),
        ApplyOutcome::Applied
    );
    assert_eq!(
        store
            .apply_event(event(
                WORKSPACE_A,
                "retention-early-edit",
                "T_SYN_A",
                "C_SYN_A",
                EARLY_DELETED_TS,
                "1700000002.000001",
                upsert("synthetic early edit", "U_SYN_A"),
            ))
            .await
            .unwrap(),
        ApplyOutcome::Applied
    );
    assert_eq!(
        store
            .apply_event(event(
                WORKSPACE_A,
                "retention-early-delete",
                "T_SYN_A",
                "C_SYN_A",
                EARLY_DELETED_TS,
                "1700000003.000001",
                Change::Delete,
            ))
            .await
            .unwrap(),
        ApplyOutcome::Applied
    );
    let early_message_id = message_id(&owner, EARLY_DELETED_TS).await;
    sqlx::query(
        "UPDATE deletion_tombstones
         SET retention_until = clock_timestamp() + interval '1 hour'
         WHERE workspace_id = $1 AND channel_id = $2 AND source_ts = $3",
    )
    .bind(WORKSPACE_A)
    .bind(CHANNEL_A)
    .bind(EARLY_DELETED_TS)
    .execute(&owner)
    .await
    .expect("set one synthetic tombstone test gate");
    let early_retention_until = tombstone_retention_until(&owner, EARLY_DELETED_TS).await;

    let initial = SyntheticFixture::load()
        .unwrap()
        .events
        .into_iter()
        .find(|fixture_event| fixture_event.event_id == "evt-duplicate")
        .expect("core fixture duplicate message");
    assert_eq!(initial.source.ts.as_str(), FIXTURE_TS);
    assert_eq!(
        store.apply_event(initial.clone()).await.unwrap(),
        ApplyOutcome::Applied
    );
    assert_eq!(
        store
            .apply_event(event(
                WORKSPACE_A,
                "retention-source-edit",
                "T_SYN_A",
                "C_SYN_A",
                FIXTURE_TS,
                "1700000006.000001",
                unresolved_upsert("synthetic edited retention source", "U_SYN_A"),
            ))
            .await
            .unwrap(),
        ApplyOutcome::Applied
    );
    let target_message_id = message_id(&owner, FIXTURE_TS).await;
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM message_unresolved_files WHERE message_id = $1"
        )
        .bind(target_message_id)
        .fetch_one(&owner)
        .await
        .unwrap(),
        1
    );

    // This timestamp is synthetic but deliberately outside the fixed allowlist.
    assert_eq!(
        store
            .apply_event(event(
                WORKSPACE_A,
                "retention-out-of-scope-upsert",
                "T_SYN_A",
                "C_SYN_A",
                OUT_OF_SCOPE_TS,
                OUT_OF_SCOPE_TS,
                upsert("synthetic out-of-scope sentinel", "U_SYN_A"),
            ))
            .await
            .unwrap(),
        ApplyOutcome::Applied
    );

    // A single parent-message lifetime governs its raw and revision data; an
    // independent raw/revision deadline is rejected by policy validation.
    // This explicit ten-year synthetic period is not yet due for the fixture.
    let first_as_of = Utc::now() + Duration::seconds(30);
    let not_due = D0SyntheticRetentionPolicy::new(
        first_as_of,
        Duration::days(3650),
        Duration::days(3650),
        Duration::days(3650),
    )
    .unwrap();
    let first_report = apply_d0_synthetic_retention(&store, &not_due)
        .await
        .unwrap();
    assert!(first_report.unresolved_purge_jobs >= 1);
    assert!(
        first_report
            .delete_events
            .iter()
            .all(|outcome| outcome.message_id != target_message_id)
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT state FROM messages WHERE id = $1")
            .bind(target_message_id)
            .fetch_one(&owner)
            .await
            .unwrap(),
        "visible"
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM message_revisions WHERE message_id = $1",
        )
        .bind(early_message_id)
        .fetch_one(&owner)
        .await
        .unwrap(),
        1
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM event_inbox
             WHERE workspace_id = $1 AND source_channel_id = 'C_SYN_A' AND source_ts = $2
               AND payload = '{\"purged\":true}'::jsonb",
        )
        .bind(WORKSPACE_A)
        .bind(EARLY_DELETED_TS)
        .fetch_one(&owner)
        .await
        .unwrap(),
        0
    );
    assert_eq!(
        store.apply_event(initial.clone()).await.unwrap(),
        ApplyOutcome::Duplicate
    );
    let conflicting = IngestEvent {
        change: upsert("synthetic conflicting resend", "U_SYN_A"),
        ..initial.clone()
    };
    assert_eq!(
        store.apply_event(conflicting).await.unwrap(),
        ApplyOutcome::Uncertain
    );

    // The parent message's one-day lifetime expires even though its raw and
    // revision rows were received recently. They remain attached to the
    // existing purge job; the future test clock never becomes a source version.
    let due = D0SyntheticRetentionPolicy::new(
        Utc::now() + Duration::seconds(30),
        Duration::days(1),
        Duration::days(1),
        Duration::days(1),
    )
    .unwrap();
    let due_report = apply_d0_synthetic_retention(&store, &due).await.unwrap();
    let target_delete = due_report
        .delete_events
        .iter()
        .find(|outcome| outcome.message_id == target_message_id)
        .expect("policy delete for the fixed synthetic message");
    assert_eq!(target_delete.outcome, ApplyOutcome::Applied);
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM message_unresolved_files WHERE message_id = $1"
        )
        .bind(target_message_id)
        .fetch_one(&owner)
        .await
        .unwrap(),
        0
    );
    assert!(due_report.unresolved_purge_jobs >= 2);
    assert_eq!(
        tombstone_retention_until(&owner, EARLY_DELETED_TS).await,
        early_retention_until
    );

    let target =
        sqlx::query("SELECT state, body_text, source_version_micros FROM messages WHERE id = $1")
            .bind(target_message_id)
            .fetch_one(&owner)
            .await
            .unwrap();
    assert_eq!(target.try_get::<String, _>("state").unwrap(), "deleted");
    assert!(
        target
            .try_get::<Option<String>, _>("body_text")
            .unwrap()
            .is_none()
    );
    let current_version: i64 = target.try_get("source_version_micros").unwrap();
    let deleted_version: i64 = sqlx::query_scalar(
        "SELECT deleted_version_micros FROM deletion_tombstones
         WHERE workspace_id = $1 AND channel_id = $2 AND source_ts = $3",
    )
    .bind(WORKSPACE_A)
    .bind(CHANNEL_A)
    .bind(FIXTURE_TS)
    .fetch_one(&owner)
    .await
    .unwrap();
    assert_eq!(deleted_version, current_version);
    assert!(deleted_version < due.as_of.timestamp_micros());

    // The retention API only queues existing purge work. It does not redact
    // inbox payloads or delete revisions outside that worker transaction.
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM message_revisions WHERE message_id = $1 AND expires_at IS NULL",
        )
        .bind(target_message_id)
        .fetch_one(&owner)
        .await
        .unwrap(),
        1
    );
    let inbox = sqlx::query(
        "SELECT count(*) AS total,
                count(*) FILTER (WHERE payload = '{\"purged\":true}'::jsonb) AS redacted,
                 count(*) FILTER (WHERE event_id = 'evt-duplicate') AS source_identity
         FROM event_inbox WHERE workspace_id = $1 AND source_channel_id = 'C_SYN_A'
           AND source_ts = $2",
    )
    .bind(WORKSPACE_A)
    .bind(FIXTURE_TS)
    .fetch_one(&owner)
    .await
    .unwrap();
    assert!(inbox.try_get::<i64, _>("total").unwrap() >= 3);
    assert_eq!(inbox.try_get::<i64, _>("redacted").unwrap(), 0);
    assert_eq!(inbox.try_get::<i64, _>("source_identity").unwrap(), 1);
    assert_eq!(
        sqlx::query_scalar::<_, Option<DateTime<Utc>>>(
            "SELECT expires_at FROM event_inbox
             WHERE workspace_id = $1 AND event_id = 'evt-duplicate'",
        )
        .bind(WORKSPACE_A)
        .fetch_one(&owner)
        .await
        .unwrap(),
        None
    );

    // An exact resend remains comparable until the normal purge job runs;
    // a new late event is fenced by the durable tombstone.
    assert_eq!(
        store.apply_event(initial).await.unwrap(),
        ApplyOutcome::Duplicate
    );
    assert_eq!(
        store
            .apply_event(event(
                WORKSPACE_A,
                "retention-late-import",
                "T_SYN_A",
                "C_SYN_A",
                FIXTURE_TS,
                "1700000007.000001",
                upsert("synthetic late import", "U_SYN_A"),
            ))
            .await
            .unwrap(),
        ApplyOutcome::Tombstoned
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT state FROM messages WHERE id = $1")
            .bind(target_message_id)
            .fetch_one(&owner)
            .await
            .unwrap(),
        "deleted"
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>(
            "SELECT state FROM messages WHERE workspace_id = $1 AND channel_id = $2 AND source_ts = $3",
        )
        .bind(WORKSPACE_A)
        .bind(CHANNEL_A)
        .bind(OUT_OF_SCOPE_TS)
        .fetch_one(&owner)
        .await
        .unwrap(),
        "visible"
    );
}

#[tokio::test]
#[ignore = "requires dedicated synthetic PostgreSQL; run on WSL only"]
async fn postgres_core_fixture_attachment_retention_counts_purge_until_external_ack() {
    let owner_url = std::env::var("TEST_DATABASE_URL")
        .expect("TEST_DATABASE_URL must target the dedicated synthetic owner database");
    let app_url = std::env::var("TEST_APP_DATABASE_URL")
        .expect("TEST_APP_DATABASE_URL must target the dedicated synthetic app database");
    db_guard::assert_dedicated_test_databases(&owner_url, &app_url);
    let owner = PgPoolOptions::new()
        .max_connections(4)
        .connect(&owner_url)
        .await
        .expect("owner test database connection");
    PgStore::migrate(&owner).await.expect("owner migration");
    seed_targets(&owner).await;
    reset_fixture_attachment(&owner).await;

    let app = PgPoolOptions::new()
        .max_connections(4)
        .connect(&app_url)
        .await
        .expect("app test database connection");
    let store = PgStore::new(app, CURSOR_KEY.to_vec()).expect("synthetic cursor key");
    let fixture = SyntheticFixture::load().expect("checked-in synthetic core fixture");
    let file_event = fixture
        .events
        .iter()
        .find(|event| event.event_id == "evt-bot-file")
        .expect("core fixture bot attachment event")
        .clone();
    assert_eq!(file_event.workspace_id, WORKSPACE_A);
    assert_eq!(file_event.source.team_id, "T_SYN_A");
    assert_eq!(file_event.source.channel_id, "C_SYN_A");
    assert_eq!(file_event.source.ts.as_str(), FILE_FIXTURE_TS);
    match &file_event.change {
        Change::Upsert { files, .. } => {
            assert_eq!(files.len(), 1);
            assert_eq!(files[0].slack_file_id, "F_SYN_001");
        }
        Change::Delete => panic!("core fixture bot attachment must be an upsert"),
    }
    assert_eq!(
        store.apply_event(file_event).await.unwrap(),
        ApplyOutcome::Applied
    );

    let target_message_id = message_id(&owner, FILE_FIXTURE_TS).await;
    let file_id: Uuid =
        sqlx::query_scalar("SELECT file_id FROM message_files WHERE message_id = $1")
            .bind(target_message_id)
            .fetch_one(&owner)
            .await
            .expect("fixture attachment link");
    let download_lease = store
        .claim_job(
            "synthetic-retention-file-worker",
            &["file_download".to_owned()],
            Duration::seconds(30),
        )
        .await
        .unwrap()
        .expect("fixture attachment download lease");
    assert_eq!(download_lease.message_id, Some(target_message_id));
    let object_ref = Uuid::new_v4().to_string();
    let checksum = [0x52_u8; 32];
    // The D0 file worker records the object in the ledger before publishing it.
    sqlx::query(
        "GRANT INSERT, UPDATE (hold_reason, verified_at) ON file_objects TO slacklogger_app",
    )
    .execute(&owner)
    .await
    .expect("grant synthetic ledger writes");
    store
        .register_file_object(&NewFileObject {
            workspace_id: WORKSPACE_A,
            object_ref: object_ref.clone(),
            slack_file_id: Some("F_SYN_001".to_owned()),
            origin: ObjectOrigin::Fetched,
            hold: HoldReason::NotReady,
            facts: FileObjectFacts {
                content_bytes: 5,
                content_sha256: checksum,
                content_kind: "other".to_owned(),
                object_bytes: 205,
                object_sha256: [0x53; 32],
                crypto_format: "age-v1".to_owned(),
                key_version: "d0-age-x25519-v1".to_owned(),
            },
        })
        .await
        .unwrap();
    assert!(
        store
            .complete_file_download(
                download_lease.id,
                download_lease.lease_token,
                file_id,
                &object_ref,
                &checksum,
                "age-v1",
                "d0-age-x25519-v1",
            )
            .await
            .unwrap()
    );

    let policy = D0SyntheticRetentionPolicy::new(
        Utc::now() + Duration::seconds(30),
        Duration::zero(),
        Duration::zero(),
        Duration::zero(),
    )
    .unwrap();
    let report = apply_d0_synthetic_retention(&store, &policy).await.unwrap();
    assert_eq!(report.message_candidates, 1);
    assert_eq!(report.delete_events.len(), 1);
    assert_eq!(report.delete_events[0].message_id, target_message_id);
    assert_eq!(report.delete_events[0].outcome, ApplyOutcome::Applied);
    assert_eq!(report.unresolved_purge_jobs, 1);

    let purge_lease = store
        .claim_job(
            "synthetic-retention-purge-worker",
            &["purge_message".to_owned()],
            Duration::seconds(30),
        )
        .await
        .unwrap()
        .expect("fixture attachment purge lease");
    let first_purge = store
        .purge_message(purge_lease.id, purge_lease.lease_token)
        .await
        .unwrap()
        .expect("live fixture attachment purge lease");
    assert_eq!(first_purge.status, PurgeStatus::RetryPendingExternalObject);
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT source_team_id FROM messages WHERE id = $1")
            .bind(target_message_id)
            .fetch_one(&owner)
            .await
            .unwrap(),
        "[purged]"
    );

    // purge_message deliberately redacts source_team_id before the object
    // worker acknowledges deletion.  The fixed workspace/channel/source-ts
    // scope must still expose this retry-wait job to retention reporting.
    let awaiting_ack = apply_d0_synthetic_retention(&store, &policy).await.unwrap();
    assert_eq!(awaiting_ack.message_candidates, 0);
    assert_eq!(awaiting_ack.unresolved_purge_jobs, 1);
    assert!(
        store
            .acknowledge_file_object_purged(file_id, &object_ref)
            .await
            .unwrap()
    );

    let after_ack = apply_d0_synthetic_retention(&store, &policy).await.unwrap();
    assert_eq!(after_ack.unresolved_purge_jobs, 1);
    let final_purge_lease = store
        .claim_job(
            "synthetic-retention-purge-worker",
            &["purge_message".to_owned()],
            Duration::seconds(30),
        )
        .await
        .unwrap()
        .expect("requeued fixture attachment purge lease after acknowledgement");
    assert_eq!(final_purge_lease.id, purge_lease.id);
    let final_purge = store
        .purge_message(final_purge_lease.id, final_purge_lease.lease_token)
        .await
        .unwrap()
        .expect("live requeued fixture attachment purge lease");
    assert_eq!(final_purge.status, PurgeStatus::Completed);
    let completed = apply_d0_synthetic_retention(&store, &policy).await.unwrap();
    assert_eq!(completed.unresolved_purge_jobs, 0);
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT state FROM jobs WHERE id = $1")
            .bind(purge_lease.id)
            .fetch_one(&owner)
            .await
            .unwrap(),
        "succeeded"
    );
}

async fn seed_targets(owner: &PgPool) {
    sqlx::query(
        "INSERT INTO workspaces (id, slack_team_id, display_name, state)
         VALUES ($1, 'T_SYN_A', 'Synthetic Workspace A', 'enabled'),
                ($2, 'T_SYN_B', 'Synthetic Workspace B', 'enabled')
         ON CONFLICT (id) DO NOTHING",
    )
    .bind(WORKSPACE_A)
    .bind(WORKSPACE_B)
    .execute(owner)
    .await
    .expect("seed synthetic workspaces");
    sqlx::query(
        "INSERT INTO channels (id, workspace_id, slack_channel_id, name, kind, collected)
         VALUES ($1, $2, 'C_SYN_A', 'synthetic-retention-a', 'public', true),
                ($3, $4, 'C_SYN_B', 'synthetic-retention-b', 'public', true)
         ON CONFLICT (id) DO NOTHING",
    )
    .bind(CHANNEL_A)
    .bind(WORKSPACE_A)
    .bind(CHANNEL_B)
    .bind(WORKSPACE_B)
    .execute(owner)
    .await
    .expect("seed synthetic channels");
    sqlx::query(
        "INSERT INTO collection_targets (workspace_id, channel_id, approved_scope, enabled)
         VALUES ($1, $2, 'messages', true), ($3, $4, 'messages', true)
         ON CONFLICT (workspace_id, channel_id) DO UPDATE SET enabled = true",
    )
    .bind(WORKSPACE_A)
    .bind(CHANNEL_A)
    .bind(WORKSPACE_B)
    .bind(CHANNEL_B)
    .execute(owner)
    .await
    .expect("seed synthetic collection targets");
}

async fn reset_message(owner: &PgPool, workspace_id: Uuid, channel_id: Uuid, source_ts: &str) {
    sqlx::query(
        "DELETE FROM message_files WHERE message_id IN (
             SELECT id FROM messages WHERE workspace_id = $1 AND channel_id = $2 AND source_ts = $3
         )",
    )
    .bind(workspace_id)
    .bind(channel_id)
    .bind(source_ts)
    .execute(owner)
    .await
    .expect("clear synthetic message file links");
    sqlx::query(
        "DELETE FROM messages WHERE workspace_id = $1 AND channel_id = $2 AND source_ts = $3",
    )
    .bind(workspace_id)
    .bind(channel_id)
    .bind(source_ts)
    .execute(owner)
    .await
    .expect("clear synthetic test message");
    sqlx::query(
        "DELETE FROM deletion_tombstones WHERE workspace_id = $1 AND channel_id = $2 AND source_ts = $3",
    )
    .bind(workspace_id)
    .bind(channel_id)
    .bind(source_ts)
    .execute(owner)
    .await
    .expect("clear synthetic tombstone");
    sqlx::query(
        "DELETE FROM event_inbox WHERE workspace_id = $1 AND source_channel_id = 'C_SYN_A' AND source_ts = $2",
    )
    .bind(workspace_id)
    .bind(source_ts)
    .execute(owner)
    .await
    .expect("clear synthetic inbox rows");
}

async fn reset_fixture_attachment(owner: &PgPool) {
    reset_message(owner, WORKSPACE_A, CHANNEL_A, FILE_FIXTURE_TS).await;
    let file_id = sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM files WHERE workspace_id = $1 AND slack_file_id = 'F_SYN_001'",
    )
    .bind(WORKSPACE_A)
    .fetch_optional(owner)
    .await
    .expect("find existing synthetic fixture attachment");
    if let Some(file_id) = file_id {
        sqlx::query("DELETE FROM file_object_retirements WHERE file_id = $1")
            .bind(file_id)
            .execute(owner)
            .await
            .expect("clear prior synthetic fixture attachment retirements");
        sqlx::query("DELETE FROM files WHERE id = $1")
            .bind(file_id)
            .execute(owner)
            .await
            .expect("clear prior synthetic fixture attachment row");
    }
}

async fn message_id(owner: &PgPool, source_ts: &str) -> Uuid {
    sqlx::query_scalar(
        "SELECT id FROM messages WHERE workspace_id = $1 AND channel_id = $2 AND source_ts = $3",
    )
    .bind(WORKSPACE_A)
    .bind(CHANNEL_A)
    .bind(source_ts)
    .fetch_one(owner)
    .await
    .expect("synthetic message row")
}

async fn tombstone_retention_until(owner: &PgPool, source_ts: &str) -> DateTime<Utc> {
    sqlx::query_scalar(
        "SELECT retention_until FROM deletion_tombstones
         WHERE workspace_id = $1 AND channel_id = $2 AND source_ts = $3",
    )
    .bind(WORKSPACE_A)
    .bind(CHANNEL_A)
    .bind(source_ts)
    .fetch_one(owner)
    .await
    .expect("synthetic tombstone row")
}

fn unresolved_upsert(text: &str, author_id: &str) -> Change {
    let mut change = upsert(text, author_id);
    let Change::Upsert {
        unresolved_files, ..
    } = &mut change
    else {
        unreachable!()
    };
    unresolved_files.push(archive_core::UnresolvedFileInput {
        slack_file_id: "F_SYN_RETENTION_UNRESOLVED".into(),
        name: Some("synthetic-retention.txt".into()),
        mime_type: Some("text/plain".into()),
        size: Some(7),
        reason: archive_core::UnresolvedFileReason::AccessLimited,
        lineage: archive_core::AttachmentLineage {
            source_file_sha256: "a".repeat(64),
            record_index: 0,
            attachment_index: 0,
            parser_revision: "synthetic-retention-v1".into(),
        },
    });
    change
}

fn upsert(text: &str, author_id: &str) -> Change {
    Change::Upsert {
        text: text.to_owned(),
        author_id: author_id.to_owned(),
        thread_ts: None,
        subtype: None,
        files: Vec::new(),
        unresolved_files: Vec::new(),
    }
}

fn event(
    workspace_id: Uuid,
    event_id: &str,
    team_id: &str,
    channel_id: &str,
    source_ts: &str,
    version: &str,
    change: Change,
) -> IngestEvent {
    IngestEvent {
        workspace_id,
        event_id: event_id.to_owned(),
        source: SourceKey {
            team_id: team_id.to_owned(),
            channel_id: channel_id.to_owned(),
            ts: SlackTs::parse(source_ts).expect("synthetic source timestamp"),
        },
        source_kind: SourceKind::Event,
        source_version: SlackTs::parse(version).expect("synthetic version timestamp"),
        change,
    }
}
