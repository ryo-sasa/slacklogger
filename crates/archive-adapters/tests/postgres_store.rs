//! Behaviour coverage for the PostgreSQL adapter.
//!
//! These tests deliberately use two connections: the owner connection only
//! migrates/seeds/inspects the disposable database, while every operation
//! under test goes through `PgStore` using `TEST_APP_DATABASE_URL`.  No
//! external Slack/AWS service is contacted and all rows are synthetic.

use archive_adapters::{
    EmbeddingBatchWrite, EmbeddingChunkWrite, EmbeddingWrite, JobLease, MentionPeriod,
    MentionTotals, PgStore, PurgeStatus,
    attachments::{
        FileAccessOutcome, FileObjectFacts, HoldReason, LinkOutcome, NewFileObject, ObjectOrigin,
        Registration, UnavailableOutcome, UnavailableReason, UnresolvedAvailability,
    },
};
use archive_core::{
    ApplyOutcome, ArchiveError, AttachmentLineage, Change, EmbeddingKind, EmbeddingProvider,
    FileDelivery, FileInput, ImportHeldRecord, ImportPageMetadata, ImportScope, ImportScopeLink,
    ImportSourcePageState, ImportUnresolvedAttachment, IngestEvent, IngestPage, ModelSpec,
    PageRequest, SearchMode, SearchRequest, SlackTs, SourceKey, SourceKind, SyntheticFixture,
    UnresolvedFileInput, UnresolvedFileReason,
};
use archive_sources::{
    ImportCommitOutcome, ImportMapping, ImportParser, ImportProvenance, ImportRunError,
    ImportRunOptions, ImportStore, SlackApiConfig, SlackToken, SlackWebApiSource, SourceError,
    SourceRequestKind, StoreError, run_import,
};
use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, Duration, Utc};
use hmac::{Hmac, Mac};
use serde_json::{Value, json};
use sha2::Sha256;
use sqlx::Acquire;
use sqlx::{
    PgPool, Row,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use std::collections::BTreeMap;
use std::str::FromStr;
use std::sync::Arc;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::Barrier,
    task::JoinHandle,
};
use uuid::Uuid;

#[path = "../../../tests/support/db_guard.rs"]
mod db_guard;

#[path = "../../../apps/slacklogger/tests/support/d0_isolation.rs"]
mod d0_isolation;

type HmacSha256 = Hmac<Sha256>;

const CURSOR_KEY: [u8; 32] = [42; 32];
const TOKEN_A: &str = "synthetic-token-a-v1";
const TOKEN_B: &str = "synthetic-token-b-v1";
const MODEL_NAME: &str = "synthetic-test-model";
const MODEL_REVISION: &str = "synthetic-rev-1";

// Conversion regression helpers use the same guarded, disposable synthetic
// setup as all existing cases. These tests remain ignored on portable hosts.
fn conversion_fixture(
    db: &TestDb,
    kind: u8,
    source_id: Uuid,
    observed_at: &str,
) -> archive_sources::PreparedLegacyImport {
    use archive_sources::{
        LegacyAttachmentMapping, LegacyAuthorColumn, LegacyAuthorKind, LegacyCell, LegacyColumnMap,
        LegacyDecodedRow, LegacyFileColumns, LegacyOriginalSource, convert_legacy_rows,
        prepare_legacy_import,
    };
    let mapping = ImportMapping::single(
        db.fixture.workspace_a,
        db.fixture.channel_a,
        "T01SYNTH001",
        "C01SYNTH001",
    )
    .unwrap();
    let columns = LegacyColumnMap {
        column_count: 7,
        message_ts: Some(0),
        author: Some(LegacyAuthorColumn {
            column: 1,
            kind: LegacyAuthorKind::User,
        }),
        text: Some(2),
        thread_ts: None,
        edited_ts: None,
        attachments: if kind == 1 {
            LegacyAttachmentMapping::ReferenceColumns(vec![LegacyFileColumns {
                id: Some(3),
                name: Some(4),
                mime_type: Some(5),
                size: Some(6),
            }])
        } else {
            LegacyAttachmentMapping::ConfirmedAbsent
        },
    };
    let rows = if kind == 3 {
        vec![]
    } else {
        vec![LegacyDecodedRow {
            row_ordinal: 42,
            cells: vec![
                LegacyCell::String(
                    if kind == 2 {
                        "held"
                    } else {
                        "1700012345.000001"
                    }
                    .into(),
                ),
                LegacyCell::String("U01SYNTH001".into()),
                LegacyCell::String("synthetic conversion body".into()),
                LegacyCell::String("F01SYNTH001".into()),
                LegacyCell::Null,
                LegacyCell::String("text/plain".into()),
                LegacyCell::String("7".into()),
            ],
        }]
    };
    let batch = convert_legacy_rows(
        &rows,
        Some(&columns),
        &mapping,
        LegacyOriginalSource {
            source_id,
            original_sha256: format!("{kind:x}").repeat(64),
            observed_at: ts(observed_at),
        },
    )
    .unwrap();
    let mut prepared = prepare_legacy_import(&batch, &mapping).unwrap();
    if kind == 0 {
        // Synthetic XLSX coordinates only; no workbook is opened or persisted.
        prepared
            .conversion
            .xlsx_origins
            .push(archive_core::ImportConversionOrigin {
                record_index: 0,
                sheet_index: 0,
                original_row: 43,
            });
        let key = prepared
            .conversion
            .checkpoint_key(
                mapping.workspace_id,
                mapping.channel_id,
                "T01SYNTH001",
                "C01SYNTH001",
            )
            .unwrap();
        prepared.page.checkpoint_key = key.clone();
        prepared.scope.scope_key = key;
    }
    prepared
}

async fn conversion_db() -> TestDb {
    let db = setup().await;
    sqlx::query("UPDATE workspaces SET slack_team_id='T01SYNTH001' WHERE id=$1")
        .bind(db.fixture.workspace_a)
        .execute(&db.owner)
        .await
        .unwrap();
    sqlx::query("UPDATE channels SET slack_channel_id='C01SYNTH001' WHERE id=$1")
        .bind(db.fixture.channel_a)
        .execute(&db.owner)
        .await
        .unwrap();
    db
}

async fn assert_conversion_zero_writes(db: &TestDb) {
    for table in [
        "messages",
        "event_inbox",
        "ingest_checkpoints",
        "import_page_reports",
        "import_scopes",
    ] {
        let count: i64 = sqlx::query_scalar(&format!(
            "SELECT count(*) FROM {table} WHERE workspace_id=$1"
        ))
        .bind(db.fixture.workspace_a)
        .fetch_one(&db.owner)
        .await
        .unwrap();
        assert_eq!(count, 0, "synthetic conversion must roll back {table}");
    }
    for table in [
        "import_conversion_reports",
        "import_conversion_rows",
        "import_conversion_observations",
    ] {
        let count: i64 = sqlx::query_scalar(&format!("SELECT count(*) FROM {table}"))
            .fetch_one(&db.owner)
            .await
            .unwrap();
        assert_eq!(count, 0, "synthetic sidecar must roll back {table}");
    }
}

#[tokio::test]
#[ignore = "requires guarded disposable synthetic PostgreSQL owner/app roles; never run on Mac"]
async fn conversion_lineage_full_unresolved_held_empty_replay_and_observations() {
    let db = conversion_db().await;
    for kind in 0..4 {
        let first = conversion_fixture(&db, kind, Uuid::from_u128(300), "1900000000.000001");
        let metadata = first.metadata.clone();
        let expected_hash = first.conversion.immutable_sha256().unwrap();
        db.store
            .ingest_prepared_legacy_import(first.clone())
            .await
            .unwrap();
        db.store.ingest_prepared_legacy_import(first).await.unwrap();
        let later = conversion_fixture(&db, kind, Uuid::from_u128(301), "1900000001.000001");
        db.store.ingest_prepared_legacy_import(later).await.unwrap();
        let row = sqlx::query(
            "SELECT r.id, r.source_name, r.observed_at, r.records_seen,
            r.records_held, r.attachments_unresolved, c.immutable_sha256
            FROM import_page_reports r JOIN import_conversion_reports c ON c.report_id=r.id
            WHERE r.workspace_id=$1 AND r.source_file_sha256=$2",
        )
        .bind(db.fixture.workspace_a)
        .bind(&metadata.source_file_sha256)
        .fetch_one(&db.owner)
        .await
        .unwrap();
        let id: Uuid = row.get("id");
        assert_eq!(row.get::<String, _>("source_name"), metadata.source_name);
        assert_eq!(row.get::<String, _>("observed_at"), metadata.observed_at);
        assert_eq!(row.get::<String, _>("immutable_sha256"), expected_hash);
        assert_eq!(
            row.get::<i64, _>("records_seen"),
            if kind == 3 { 0 } else { 1 }
        );
        assert_eq!(row.get::<i64, _>("records_held"), i64::from(kind == 2));
        assert_eq!(
            row.get::<i64, _>("attachments_unresolved"),
            i64::from(kind == 1)
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM import_conversion_observations WHERE report_id=$1"
            )
            .bind(id)
            .fetch_one(&db.owner)
            .await
            .unwrap(),
            2
        );
        let count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM import_conversion_rows WHERE report_id=$1")
                .bind(id)
                .fetch_one(&db.owner)
                .await
                .unwrap();
        assert_eq!(count, if kind == 3 { 0 } else { 1 });
        if kind != 3 {
            let stored = sqlx::query("SELECT record_index,row_ordinal,event_id,hold_reason,sheet_index,original_row FROM import_conversion_rows WHERE report_id=$1")
                .bind(id).fetch_one(&db.owner).await.unwrap();
            assert_eq!(stored.get::<i64, _>("record_index"), 0);
            assert_eq!(stored.get::<i64, _>("row_ordinal"), 42);
            assert!(stored.get::<String, _>("event_id").starts_with("legacy:"));
            assert_eq!(
                stored.get::<Option<String>, _>("hold_reason").is_some(),
                kind == 2
            );
            assert_eq!(
                stored.get::<Option<i64>, _>("sheet_index"),
                if kind == 0 { Some(0) } else { None }
            );
            assert_eq!(
                stored.get::<Option<i64>, _>("original_row"),
                if kind == 0 { Some(43) } else { None }
            );
        }
        assert_eq!(
            sqlx::query_scalar::<_, String>(
                "SELECT coverage_state FROM import_scopes WHERE scope_key=$1"
            )
            .bind(metadata_to_conversion_scope(&db, kind))
            .fetch_one(&db.owner)
            .await
            .unwrap(),
            "partial" // The selected chunk never proves whole-workbook coverage.
        );
    }
}

/// One read of a history page, as the collector commits it.
async fn read_reaction_page(db: &TestDb, key: &str, records: Vec<Value>) {
    let mapping = ImportMapping::single(
        db.fixture.workspace_a,
        db.fixture.channel_a,
        "T_SYN_A",
        "C_SYN_A",
    )
    .unwrap();
    let payload = serde_json::to_vec(&json!({"ok": true, "messages": records})).unwrap();
    let mut source = archive_sources::MockSlackSource::new([archive_sources::MockReply::page(
        None, payload, None,
    )]);
    let report = run_import(
        &mut source,
        &mut PgImportStore(db.store.clone()),
        &ImportParser::new(archive_sources::PUBLIC_COLLECTOR_PARSER_REVISION).unwrap(),
        &mapping,
        SourceKind::History,
        archive_sources::ImportProvenance::new(
            "slack:conversations.history",
            Utc::now().to_rfc3339(),
            SourceKind::History,
        )
        .unwrap(),
        key,
        ImportRunOptions {
            request_kind: SourceRequestKind::History {
                oldest: None,
                latest: None,
                inclusive: false,
            },
            ..ImportRunOptions::default()
        },
    )
    .await
    .expect("synthetic reaction read");
    assert_eq!(report.pages_committed, 1);
}

#[tokio::test]
#[ignore = "requires guarded disposable synthetic PostgreSQL owner/app roles; never run on Mac"]
async fn reactions_follow_each_read_without_a_new_message_version() {
    let db = setup().await;
    let (first, second) = ("U0SYNTHAAA", "U0SYNTHBBB");
    sqlx::query(
        "INSERT INTO slack_users (workspace_id, slack_user_id, display_name, deleted)
         VALUES ($1, $2, 'Synthetic reactor one', false),
                ($1, $3, 'Synthetic reactor two', false)",
    )
    .bind(db.fixture.workspace_a)
    .bind(first)
    .bind(second)
    .execute(&db.owner)
    .await
    .unwrap();
    let now = Utc::now().timestamp();
    let recent = format!("{}.000001", now - 3600);
    let quiet = format!("{}.000001", now - 1800);
    let old = "1700000700.000001".to_owned();
    let record = |ts: &str, reactions: Option<Value>| {
        let mut value =
            json!({"type": "message", "user": "U_SYN_A", "text": "synthetic", "ts": ts});
        if let Some(reactions) = reactions {
            value["reactions"] = reactions;
        }
        value
    };
    let one = |name: &str, count: u32, users: &[&str]| json!({"name": name, "count": count, "users": users});

    read_reaction_page(
        &db,
        "synthetic-reactions-1",
        vec![
            record(
                &recent,
                Some(json!([
                    one("+1", 3, &[first]),
                    one("synthetic_custom", 1, &[second])
                ])),
            ),
            record(&quiet, None),
            record(&old, Some(json!([one("eyes", 1, &[first])]))),
        ],
    )
    .await;

    let stored = |ts: String| {
        let owner = db.owner.clone();
        async move {
            sqlx::query_as::<_, (Value, String, i32)>(
                "SELECT r.reactions, r.source, r.kinds FROM message_reactions r
                 JOIN messages m ON m.id = r.message_id WHERE m.source_ts = $1",
            )
            .bind(ts)
            .fetch_optional(&owner)
            .await
            .unwrap()
        }
    };
    assert_eq!(stored(recent.clone()).await.unwrap().2, 2);
    assert_eq!(stored(quiet.clone()).await.unwrap().0, json!([]));
    assert_eq!(stored(old.clone()).await.unwrap().2, 1);

    let served = || async {
        db.store
            .messages(
                &db.auth_a,
                db.fixture.workspace_a,
                db.fixture.channel_a,
                PageRequest {
                    limit: 50,
                    cursor: None,
                },
            )
            .await
            .unwrap()
    };
    let page = served().await;
    let message = page
        .items
        .iter()
        .find(|m| m.source.ts == recent)
        .unwrap()
        .clone();
    assert_eq!(
        message
            .reactions
            .iter()
            .map(|r| (r.name.as_str(), r.count, r.users.len()))
            .collect::<Vec<_>>(),
        [("+1", 3, 1), ("synthetic_custom", 1, 1)]
    );
    assert_eq!(page.user_names[first], "Synthetic reactor one");
    assert_eq!(page.user_names[second], "Synthetic reactor two");

    // The same message version, read again: one reaction gone, one changed,
    // one added to another message.  The old message comes back bare.
    read_reaction_page(
        &db,
        "synthetic-reactions-2",
        vec![
            record(&recent, Some(json!([one("+1", 2, &[first, second])]))),
            record(&quiet, Some(json!([one("tada", 1, &[second])]))),
            record(&old, None),
        ],
    )
    .await;
    assert_eq!(
        stored(recent.clone()).await.unwrap().0,
        json!([one("+1", 2, &[first, second])])
    );
    assert_eq!(stored(quiet.clone()).await.unwrap().2, 1);
    // An empty set never clears a message past the 90 days Slack shows.
    assert_eq!(stored(old.clone()).await.unwrap().2, 1);

    // What an export brought in gives way to what Slack shows now.
    sqlx::query(
        "UPDATE message_reactions SET source = 'export' WHERE message_id =
             (SELECT id FROM messages WHERE source_ts = $1)",
    )
    .bind(&recent)
    .execute(&db.owner)
    .await
    .unwrap();
    read_reaction_page(
        &db,
        "synthetic-reactions-3",
        vec![
            record(&recent, None),
            record(&quiet, Some(json!("unreadable"))),
        ],
    )
    .await;
    let cleared = stored(recent.clone()).await.unwrap();
    assert_eq!((cleared.0, cleared.1.as_str()), (json!([]), "slack"));
    assert_eq!(stored(quiet.clone()).await.unwrap().2, 1);
    // An export row that Slack confirms unchanged counts as read from Slack.
    sqlx::query(
        "UPDATE message_reactions SET source = 'export' WHERE message_id =
             (SELECT id FROM messages WHERE source_ts = $1)",
    )
    .bind(&quiet)
    .execute(&db.owner)
    .await
    .unwrap();
    read_reaction_page(
        &db,
        "synthetic-reactions-4",
        vec![record(&quiet, Some(json!([one("tada", 1, &[second])])))],
    )
    .await;
    assert_eq!(stored(quiet.clone()).await.unwrap().1, "slack");
    let after = served().await;
    let unchanged = after.items.iter().find(|m| m.source.ts == recent).unwrap();
    assert!(unchanged.reactions.is_empty());
    assert_eq!(unchanged.content_version, message.content_version);
    let (revisions, uncertain): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM message_revisions r JOIN messages m ON m.id = r.message_id
                 WHERE m.workspace_id = $1),
                (SELECT count(*) FROM messages WHERE workspace_id = $1 AND state <> 'visible')",
    )
    .bind(db.fixture.workspace_a)
    .fetch_one(&db.owner)
    .await
    .unwrap();
    assert_eq!((revisions, uncertain), (0, 0));
}

fn metadata_to_conversion_scope(db: &TestDb, kind: u8) -> String {
    conversion_fixture(db, kind, Uuid::from_u128(300), "1900000000.000001")
        .scope
        .scope_key
}

#[tokio::test]
#[ignore = "requires guarded disposable synthetic PostgreSQL owner/app roles; never run on Mac"]
async fn conversion_lineage_persisted_header_row_hold_and_standard_conflicts_abort() {
    let db = conversion_db().await;
    let value = conversion_fixture(&db, 2, Uuid::from_u128(300), "1900000000.000001");
    db.store
        .ingest_prepared_legacy_import(value.clone())
        .await
        .unwrap();
    let id: Uuid = sqlx::query_scalar("SELECT id FROM import_page_reports WHERE workspace_id=$1")
        .bind(db.fixture.workspace_a)
        .fetch_one(&db.owner)
        .await
        .unwrap();
    for (table, field, changed) in [
        (
            "import_conversion_reports",
            "original_source_sha256",
            json!("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
        ),
        ("import_conversion_rows", "row_ordinal", json!(43)),
        (
            "import_conversion_rows",
            "hold_reason",
            json!("missing_schema"),
        ),
        ("import_held_records", "reason", json!("unsupported_shape")),
        ("import_page_reports", "records_seen", json!(2)),
    ] {
        let key = if table == "import_page_reports" {
            "id"
        } else {
            "report_id"
        };
        let old: Value = sqlx::query_scalar(&format!(
            "SELECT to_jsonb({field}) FROM {table} WHERE {key}=$1"
        ))
        .bind(id)
        .fetch_one(&db.owner)
        .await
        .unwrap();
        // Only fixed identifiers are interpolated; even fault values are bound.
        let cast = if field == "row_ordinal" || field == "records_seen" {
            "::bigint"
        } else {
            ""
        };
        let update =
            format!("UPDATE {table} SET {field}=($2::jsonb #>> '{{}}'){cast} WHERE {key}=$1");
        sqlx::query(&update)
            .bind(id)
            .bind(changed)
            .execute(&db.owner)
            .await
            .unwrap();
        assert!(matches!(
            db.store.ingest_prepared_legacy_import(value.clone()).await,
            Err(ArchiveError::InvalidInput("conversion_lineage_conflict"))
        ));
        sqlx::query(&update)
            .bind(id)
            .bind(old)
            .execute(&db.owner)
            .await
            .unwrap();
    }
    // Missing sidecar is not automatic enrichment of an old standard report.
    sqlx::query("DELETE FROM import_conversion_reports WHERE report_id=$1")
        .bind(id)
        .execute(&db.owner)
        .await
        .unwrap();
    assert!(matches!(
        db.store.ingest_prepared_legacy_import(value).await,
        Err(ArchiveError::InvalidInput("conversion_lineage_conflict"))
    ));
}

#[tokio::test]
#[ignore = "requires guarded disposable synthetic PostgreSQL owner/app roles; never run on Mac"]
async fn conversion_lineage_sidecar_fault_rolls_back_body_inbox_audit_and_checkpoint() {
    let db = conversion_db().await;
    sqlx::query(
        "CREATE FUNCTION synthetic_conversion_fault() RETURNS trigger LANGUAGE plpgsql AS
        $$ BEGIN RAISE EXCEPTION 'synthetic conversion fault'; END $$",
    )
    .execute(&db.owner)
    .await
    .unwrap();
    sqlx::query(
        "CREATE TRIGGER synthetic_conversion_fault BEFORE INSERT ON import_conversion_observations
        FOR EACH ROW EXECUTE FUNCTION synthetic_conversion_fault()",
    )
    .execute(&db.owner)
    .await
    .unwrap();
    let result = db
        .store
        .ingest_prepared_legacy_import(conversion_fixture(
            &db,
            0,
            Uuid::from_u128(300),
            "1900000000.000001",
        ))
        .await;
    sqlx::query("DROP TRIGGER synthetic_conversion_fault ON import_conversion_observations")
        .execute(&db.owner)
        .await
        .unwrap();
    sqlx::query("DROP FUNCTION synthetic_conversion_fault()")
        .execute(&db.owner)
        .await
        .unwrap();
    assert!(result.is_err());
    assert_conversion_zero_writes(&db).await;
}

#[tokio::test]
#[ignore = "requires guarded disposable synthetic PostgreSQL owner/app roles; never run on Mac"]
async fn conversion_lineage_all_held_target_mismatch_and_disabled_mapping_rejected() {
    let db = conversion_db().await;
    let value = conversion_fixture(&db, 2, Uuid::from_u128(300), "1900000000.000001");
    sqlx::query("UPDATE channels SET slack_channel_id='C02SYNTH001' WHERE id=$1")
        .bind(db.fixture.channel_a)
        .execute(&db.owner)
        .await
        .unwrap();
    assert!(matches!(
        db.store.ingest_prepared_legacy_import(value.clone()).await,
        Err(ArchiveError::InvalidInput("import_scope_mismatch"))
    ));
    assert_conversion_zero_writes(&db).await;
    sqlx::query("UPDATE channels SET slack_channel_id='C01SYNTH001' WHERE id=$1")
        .bind(db.fixture.channel_a)
        .execute(&db.owner)
        .await
        .unwrap();
    sqlx::query("UPDATE collection_targets SET enabled=false WHERE channel_id=$1")
        .bind(db.fixture.channel_a)
        .execute(&db.owner)
        .await
        .unwrap();
    assert!(matches!(
        db.store.ingest_prepared_legacy_import(value).await,
        Err(ArchiveError::NotFound)
    ));
    assert_conversion_zero_writes(&db).await;
}

struct TestDb {
    owner: PgPool,
    store: PgStore,
    fixture: SyntheticFixture,
    auth_a: archive_core::AuthContext,
    auth_b: archive_core::AuthContext,
}

struct PgImportStore(PgStore);

#[async_trait]
impl ImportStore for PgImportStore {
    async fn commit_page(
        &mut self,
        page: IngestPage,
        metadata: ImportPageMetadata,
        scope: ImportScope,
        source_state: ImportSourcePageState,
        scope_link: Option<ImportScopeLink>,
    ) -> Result<ImportCommitOutcome, StoreError> {
        self.0
            .ingest_import_page_scoped(page, metadata, scope, source_state, scope_link)
            .await
            .map(|ingest| ImportCommitOutcome { ingest })
            .map_err(StoreError::Archive)
    }

    async fn mark_cursor_expired(
        &mut self,
        workspace_id: Uuid,
        channel_id: Uuid,
        checkpoint_key: &str,
    ) -> Result<(), StoreError> {
        self.0
            .mark_import_cursor_expired(workspace_id, channel_id, checkpoint_key)
            .await
            .map_err(StoreError::Archive)
    }
}

struct HttpMockResponse {
    body: String,
}

fn http_json(value: Value) -> HttpMockResponse {
    HttpMockResponse {
        body: serde_json::to_string(&value).expect("synthetic HTTP JSON"),
    }
}

fn slack_auth_response(team_id: &str, workspace_slug: &str) -> HttpMockResponse {
    http_json(json!({
        "ok": true,
        "url": format!("https://{workspace_slug}.slack.com/"),
        "team": "Synthetic",
        "team_id": team_id,
        "user_id": "U_SYN_A"
    }))
}

fn slack_info_response(team_id: &str, channel_id: &str) -> HttpMockResponse {
    http_json(json!({
        "ok": true,
        "context_team_id": team_id,
        "channel": {
            "id": channel_id,
            "name": "synthetic-http",
            "team_id": team_id,
            "is_private": false,
            "is_im": false,
            "is_mpim": false,
            "is_channel": true,
            "is_member": true,
            "is_archived": false,
            "is_shared": false,
            "is_ext_shared": false,
            "is_org_shared": false,
            "is_group": false
        }
    }))
}

fn slack_history_response(messages: Vec<Value>, next_cursor: Option<&str>) -> HttpMockResponse {
    slack_page_response(messages, next_cursor, false)
}

fn slack_replies_response(messages: Vec<Value>, next_cursor: Option<&str>) -> HttpMockResponse {
    slack_page_response(messages, next_cursor, false)
}

fn slack_page_response(
    messages: Vec<Value>,
    next_cursor: Option<&str>,
    is_limited: bool,
) -> HttpMockResponse {
    http_json(json!({
        "ok": true,
        "messages": messages,
        "response_metadata": {"next_cursor": next_cursor.unwrap_or("")},
        "has_more": next_cursor.is_some(),
        "is_limited": is_limited
    }))
}

fn slack_invalid_cursor_response() -> HttpMockResponse {
    http_json(json!({"ok": false, "error": "invalid_cursor"}))
}

async fn http_mock_server(responses: Vec<HttpMockResponse>) -> (String, JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback HTTP mock");
    let address = listener.local_addr().expect("HTTP mock address");
    let task = tokio::spawn(async move {
        let mut requests = Vec::with_capacity(responses.len());
        for response in responses {
            let (mut stream, _) = listener.accept().await.expect("accept HTTP mock request");
            let mut bytes = Vec::new();
            loop {
                let mut chunk = [0_u8; 1024];
                let count = stream
                    .read(&mut chunk)
                    .await
                    .expect("read HTTP mock request");
                assert!(count > 0, "HTTP mock request ended before headers");
                bytes.extend_from_slice(&chunk[..count]);
                if bytes.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
                assert!(
                    bytes.len() < 64 * 1024,
                    "HTTP mock request headers too large"
                );
            }
            let request_line = String::from_utf8_lossy(&bytes)
                .split("\r\n")
                .next()
                .unwrap_or_default()
                .to_owned();
            requests.push(request_line);
            let body_len = response.body.len();
            let output = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {body_len}\r\nConnection: close\r\n\r\n{}",
                response.body
            );
            stream
                .write_all(output.as_bytes())
                .await
                .expect("write HTTP mock response");
        }
        requests
    });
    (format!("http://{address}/api/"), task)
}

fn mock_history_kind() -> SourceRequestKind {
    SourceRequestKind::History {
        oldest: Some(ts("1700000599.000000")),
        latest: Some(ts("1700000601.000000")),
        inclusive: false,
    }
}

fn mock_replies_kind(root_ts: &str) -> SourceRequestKind {
    SourceRequestKind::Replies {
        thread_ts: ts(root_ts),
        oldest: Some(ts("1700000599.000000")),
        latest: Some(ts("1700000601.000000")),
        inclusive: false,
    }
}

fn mock_source(base_url: &str, team_id: &str, channel_id: &str) -> SlackWebApiSource {
    SlackWebApiSource::from_loopback_base_url(
        SlackToken::from_secret("synthetic-http-mock-token").expect("synthetic token"),
        SlackApiConfig::new("synthetic-workspace", team_id, channel_id)
            .expect("synthetic Slack API config"),
        base_url,
    )
    .expect("loopback Slack API source")
}

#[derive(Debug, Clone)]
struct DbMessage {
    id: Uuid,
    content_version: String,
    content_hash: Vec<u8>,
    state: String,
}

#[derive(Clone)]
struct MockRealProvider;

#[async_trait]
impl EmbeddingProvider for MockRealProvider {
    fn spec(&self) -> ModelSpec {
        ModelSpec {
            name: "synthetic-real".to_owned(),
            revision: "rev-1".to_owned(),
            dimensions: 2,
            is_fake: false,
        }
    }

    fn readiness(&self) -> bool {
        true
    }

    async fn health_check(&self) -> Result<(), ArchiveError> {
        Ok(())
    }

    async fn embed(&self, _text: &str) -> Result<Vec<f32>, ArchiveError> {
        // A passage worker would normally call embed_chunks; this fallback
        // intentionally differs from embed_query so the search test proves
        // that query semantics use the dedicated provider method.
        Ok(vec![0.0, 1.0])
    }

    async fn embed_query(&self, _text: &str) -> Result<Vec<f32>, ArchiveError> {
        Ok(vec![1.0, 0.0])
    }

    async fn embed_kind(&self, kind: EmbeddingKind, text: &str) -> Result<Vec<f32>, ArchiveError> {
        match kind {
            EmbeddingKind::Query => self.embed_query(text).await,
            EmbeddingKind::Passage => self.embed(text).await,
        }
    }
}

/// Admits the owner/app pair. The fixture lane is taken only when its explicit
/// gate is set; every other run keeps the shared db_guard admission unchanged.
fn admit_databases(owner_url: &str, app_url: &str) {
    if std::env::var("SLACKLOGGER_D0_ISOLATED_USER_NAMES_TEST").is_err() {
        db_guard::assert_dedicated_test_databases(owner_url, app_url);
        return;
    }
    assert_eq!(
        std::env::var("SLACKLOGGER_MODE").ok().as_deref(),
        Some("d0"),
        "D0 only"
    );
    assert_eq!(
        std::env::var("SLACKLOGGER_D0_ISOLATED_USER_NAMES_TEST")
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

/// Synthetic ledger facts for one object whose plaintext digest is `checksum`.
fn synthetic_object_facts(checksum: [u8; 32]) -> FileObjectFacts {
    FileObjectFacts {
        content_bytes: 5,
        content_sha256: checksum,
        content_kind: "text".to_owned(),
        object_bytes: 205,
        object_sha256: [0x11; 32],
        crypto_format: "age-v1".to_owned(),
        key_version: "d0-age-x25519-v1".to_owned(),
    }
}

/// Registers the object for the file's Slack ID, then completes the lease. A
/// conflicting earlier registration is left as it is, so the store's own
/// checks decide the result.
async fn publish(
    db: &TestDb,
    lease: &JobLease,
    file_id: Uuid,
    object_ref: &str,
    checksum: [u8; 32],
) -> Result<bool, ArchiveError> {
    let file: Option<(Uuid, String)> =
        sqlx::query_as("SELECT workspace_id, slack_file_id FROM files WHERE id = $1")
            .bind(file_id)
            .fetch_optional(&db.owner)
            .await
            .unwrap();
    if let Some((workspace_id, slack_file_id)) = file {
        let registered = db
            .store
            .register_file_object(&NewFileObject {
                workspace_id,
                object_ref: object_ref.to_owned(),
                slack_file_id: Some(slack_file_id),
                origin: ObjectOrigin::Fetched,
                hold: HoldReason::NotReady,
                facts: synthetic_object_facts(checksum),
            })
            .await;
        assert!(
            matches!(
                registered,
                Ok(_) | Err(ArchiveError::InvalidInput("file_object_conflict"))
            ),
            "{registered:?}"
        );
    }
    db.store
        .complete_file_download(
            lease.id,
            lease.lease_token,
            file_id,
            object_ref,
            &checksum,
            "age-v1",
            "d0-age-x25519-v1",
        )
        .await
}

async fn job_outcome(owner: &PgPool, job_id: Uuid) -> (String, Option<String>) {
    sqlx::query_as("SELECT state, error_code FROM jobs WHERE id = $1")
        .bind(job_id)
        .fetch_one(owner)
        .await
        .unwrap()
}

async fn setup() -> TestDb {
    let owner_url = std::env::var("TEST_DATABASE_URL")
        .expect("TEST_DATABASE_URL must point to the disposable synthetic owner database");
    let app_url = std::env::var("TEST_APP_DATABASE_URL")
        .expect("TEST_APP_DATABASE_URL must point to the disposable synthetic app database");
    admit_databases(&owner_url, &app_url);
    let owner = PgPoolOptions::new()
        .max_connections(8)
        .connect(&owner_url)
        .await
        .expect("owner database connection");
    PgStore::migrate(&owner).await.expect("owner migration");
    // The D0 file worker records objects in the ledger with the app role.
    sqlx::query(
        "GRANT INSERT, UPDATE (hold_reason, verified_at) ON file_objects TO slacklogger_app",
    )
    .execute(&owner)
    .await
    .expect("grant synthetic ledger writes");
    let fixture = SyntheticFixture::default();
    reset_fixture(&owner, &fixture).await;
    seed_fixture(&owner, &fixture).await;
    let app = PgPoolOptions::new()
        .max_connections(8)
        .connect(&app_url)
        .await
        .expect("app database connection");
    let store = PgStore::new(app, CURSOR_KEY.to_vec()).expect("cursor key");
    assert!(
        store.health().await,
        "app role must read the migrated schema"
    );
    let auth_a = store
        .authenticate(TOKEN_A)
        .await
        .expect("principal A login");
    let auth_b = store
        .authenticate(TOKEN_B)
        .await
        .expect("principal B login");
    TestDb {
        owner,
        store,
        fixture,
        auth_a,
        auth_b,
    }
}

async fn reset_fixture(owner: &PgPool, fixture: &SyntheticFixture) {
    // Private-channel policy rows are never deleted in production (migration 0022
    // blocks DELETE for every role, by design). This disposable synthetic database
    // alone may drop the policy rows of the fixture workspaces so the tenant can
    // be recreated. The guard is re-enabled in the same transaction.
    // The dedicated private-channel workspace is removed in the same transaction.
    let private_workspace = private_workspace_id();
    let mut tx = owner.begin().await.expect("begin synthetic policy reset");
    sqlx::query(
        "ALTER TABLE private_channel_policies
         DISABLE TRIGGER private_channel_policy_guard",
    )
    .execute(&mut *tx)
    .await
    .expect("disable policy guard for synthetic reset");
    sqlx::query(
        "DELETE FROM private_channel_policies
         WHERE workspace_id = $1 OR workspace_id = $2 OR workspace_id = $3",
    )
    .bind(fixture.workspace_a)
    .bind(fixture.workspace_b)
    .bind(private_workspace)
    .execute(&mut *tx)
    .await
    .expect("remove prior synthetic private policies");
    sqlx::query(
        "ALTER TABLE private_channel_policies
         ENABLE TRIGGER private_channel_policy_guard",
    )
    .execute(&mut *tx)
    .await
    .expect("re-enable policy guard");
    // The attachment ledger refuses removal for every role. This disposable
    // database alone drops the fixture workspaces' rows.
    sqlx::query("ALTER TABLE file_objects DISABLE TRIGGER file_objects_row_guard")
        .execute(&mut *tx)
        .await
        .expect("disable ledger guard for synthetic reset");
    sqlx::query(
        "DELETE FROM file_objects
         WHERE workspace_id = $1 OR workspace_id = $2 OR workspace_id = $3",
    )
    .bind(fixture.workspace_a)
    .bind(fixture.workspace_b)
    .bind(private_workspace)
    .execute(&mut *tx)
    .await
    .expect("remove prior synthetic ledger rows");
    sqlx::query("ALTER TABLE file_objects ENABLE TRIGGER file_objects_row_guard")
        .execute(&mut *tx)
        .await
        .expect("re-enable ledger guard");
    sqlx::query(
        "DELETE FROM message_files
         WHERE message_id IN (SELECT id FROM messages WHERE workspace_id = $1)",
    )
    .bind(private_workspace)
    .execute(&mut *tx)
    .await
    .expect("remove prior private-workspace file references");
    sqlx::query("DELETE FROM messages WHERE workspace_id = $1")
        .bind(private_workspace)
        .execute(&mut *tx)
        .await
        .expect("remove prior private-workspace messages");
    sqlx::query("DELETE FROM workspaces WHERE id = $1")
        .bind(private_workspace)
        .execute(&mut *tx)
        .await
        .expect("remove prior private-channel workspace");
    tx.commit().await.expect("commit synthetic policy reset");

    // Remove the cross-table file references explicitly before deleting the
    // tenant.  The production schema keeps file rows RESTRICTed while a
    // message references them; this makes repeated disposable-test setup
    // independent of cascade-trigger ordering.
    sqlx::query(
        "DELETE FROM message_files
         WHERE message_id IN (SELECT id FROM messages WHERE workspace_id = $1 OR workspace_id = $2)",
    )
    .bind(fixture.workspace_a)
    .bind(fixture.workspace_b)
    .execute(owner)
    .await
    .expect("remove prior synthetic file references");
    sqlx::query("DELETE FROM messages WHERE workspace_id = $1 OR workspace_id = $2")
        .bind(fixture.workspace_a)
        .bind(fixture.workspace_b)
        .execute(owner)
        .await
        .expect("remove prior synthetic messages");
    sqlx::query(
        "DELETE FROM file_object_retirements
         WHERE file_id IN (
             SELECT id FROM files WHERE workspace_id = $1 OR workspace_id = $2
         )",
    )
    .bind(fixture.workspace_a)
    .bind(fixture.workspace_b)
    .execute(owner)
    .await
    .expect("remove prior synthetic object retirements");
    sqlx::query(
        "DELETE FROM file_object_uuid_allocations
         WHERE workspace_id = $1 OR workspace_id = $2",
    )
    .bind(fixture.workspace_a)
    .bind(fixture.workspace_b)
    .execute(owner)
    .await
    .expect("remove prior synthetic object UUID allocations");
    sqlx::query(
        "DELETE FROM file_object_uuid_registry
         WHERE workspace_id = $1 OR workspace_id = $2",
    )
    .bind(fixture.workspace_a)
    .bind(fixture.workspace_b)
    .execute(owner)
    .await
    .expect("remove prior synthetic object UUID registry entries");
    sqlx::query("DELETE FROM files WHERE workspace_id = $1 OR workspace_id = $2")
        .bind(fixture.workspace_a)
        .bind(fixture.workspace_b)
        .execute(owner)
        .await
        .expect("remove prior synthetic files");
    sqlx::query("DELETE FROM workspaces WHERE id = $1 OR id = $2")
        .bind(fixture.workspace_a)
        .bind(fixture.workspace_b)
        .execute(owner)
        .await
        .expect("remove prior synthetic workspaces");
    sqlx::query("DELETE FROM principals WHERE id = $1 OR id = $2")
        .bind(fixture.principal_a)
        .bind(fixture.principal_b)
        .execute(owner)
        .await
        .expect("remove prior synthetic principals");
    sqlx::query("DELETE FROM embedding_models WHERE name = $1")
        .bind(MODEL_NAME)
        .execute(owner)
        .await
        .expect("remove prior synthetic model");
}

async fn seed_fixture(owner: &PgPool, fixture: &SyntheticFixture) {
    let digest_a = sha256(TOKEN_A.as_bytes());
    let digest_b = sha256(TOKEN_B.as_bytes());
    sqlx::query(
        "INSERT INTO principals (id, display_name, status, authz_epoch)
         VALUES ($1, 'Synthetic A', 'enabled', 0), ($2, 'Synthetic B', 'enabled', 0)",
    )
    .bind(fixture.principal_a)
    .bind(fixture.principal_b)
    .execute(owner)
    .await
    .expect("seed principals");
    sqlx::query(
        "INSERT INTO identity_links (id, principal_id, issuer, subject, verified_at)
         VALUES ($1, $2, 'synthetic-test', 'principal-a', now()),
                ($3, $4, 'synthetic-test', 'principal-b', now())",
    )
    .bind(Uuid::from_u128(0xaaaa_0001))
    .bind(fixture.principal_a)
    .bind(Uuid::from_u128(0xbbbb_0001))
    .bind(fixture.principal_b)
    .execute(owner)
    .await
    .expect("seed verified archive identities");
    sqlx::query(
        "INSERT INTO sessions (id, principal_id, token_digest, expires_at)
         VALUES ($1, $2, $3, now() + interval '1 day'),
                ($4, $5, $6, now() + interval '1 day')",
    )
    .bind(Uuid::from_u128(0xaaaa_0002))
    .bind(fixture.principal_a)
    .bind(digest_a)
    .bind(Uuid::from_u128(0xbbbb_0002))
    .bind(fixture.principal_b)
    .bind(digest_b)
    .execute(owner)
    .await
    .expect("seed sessions");
    sqlx::query(
        "INSERT INTO workspaces (id, slack_team_id, display_name, state, policy_generation)
         VALUES ($1, 'T_SYN_A', 'Synthetic Workspace A', 'enabled', 0),
                ($2, 'T_SYN_B', 'Synthetic Workspace B', 'enabled', 0)",
    )
    .bind(fixture.workspace_a)
    .bind(fixture.workspace_b)
    .execute(owner)
    .await
    .expect("seed workspaces");
    sqlx::query(
        "INSERT INTO slack_users (workspace_id, slack_user_id, display_name, deleted)
         VALUES ($1, 'U_SYN_A', 'Synthetic A', false),
                ($1, 'U_SYN_BOT', 'Synthetic Bot', false),
                ($2, 'U_SYN_B', 'Synthetic B', false)",
    )
    .bind(fixture.workspace_a)
    .bind(fixture.workspace_b)
    .execute(owner)
    .await
    .expect("seed Slack identities");
    sqlx::query(
        "INSERT INTO slack_identity_links
            (id, principal_id, workspace_id, slack_user_id, verified_at)
         VALUES ($1, $2, $3, 'U_SYN_A', now()),
                ($4, $5, $6, 'U_SYN_B', now())",
    )
    .bind(Uuid::from_u128(0xaaaa_0003))
    .bind(fixture.principal_a)
    .bind(fixture.workspace_a)
    .bind(Uuid::from_u128(0xbbbb_0003))
    .bind(fixture.principal_b)
    .bind(fixture.workspace_b)
    .execute(owner)
    .await
    .expect("seed verified Slack links");
    let isolated = isolated_channel_id(fixture);
    sqlx::query(
        "INSERT INTO channels (id, workspace_id, slack_channel_id, name, kind, collected)
         VALUES ($1, $2, 'C_SYN_A', 'synthetic-a', 'public', true),
                ($3, $4, 'C_SYN_B', 'synthetic-b', 'public', true),
                ($5, $2, 'C_SYN_ISOLATED', 'synthetic-isolated', 'public', true)",
    )
    .bind(fixture.channel_a)
    .bind(fixture.workspace_a)
    .bind(fixture.channel_b)
    .bind(fixture.workspace_b)
    .bind(isolated)
    .execute(owner)
    .await
    .expect("seed channels");
    sqlx::query(
        "INSERT INTO collection_targets (workspace_id, channel_id, approved_scope, enabled)
         VALUES ($1, $2, 'messages', true), ($3, $4, 'messages', true), ($1, $5, 'messages', true)",
    )
    .bind(fixture.workspace_a)
    .bind(fixture.channel_a)
    .bind(fixture.workspace_b)
    .bind(fixture.channel_b)
    .bind(isolated)
    .execute(owner)
    .await
    .expect("seed collection targets");
    sqlx::query(
        "INSERT INTO memberships
            (workspace_id, channel_id, slack_user_id, state, checked_at, fresh_until, generation, source)
         VALUES ($1, $2, 'U_SYN_A', 'active', now(), now() + interval '1 day', 0, 'synthetic'),
                ($3, $4, 'U_SYN_B', 'active', now(), now() + interval '1 day', 0, 'synthetic')",
    )
    .bind(fixture.workspace_a)
    .bind(fixture.channel_a)
    .bind(fixture.workspace_b)
    .bind(fixture.channel_b)
    .execute(owner)
    .await
    .expect("seed fresh memberships");
}

fn isolated_channel_id(fixture: &SyntheticFixture) -> Uuid {
    let _ = fixture;
    Uuid::parse_str("33333333-3333-4333-8333-333333333333").expect("synthetic isolated channel id")
}

fn sha256(value: &[u8]) -> Vec<u8> {
    use sha2::Digest;
    Sha256::digest(value).to_vec()
}

fn ts(value: &str) -> SlackTs {
    SlackTs::parse(value).expect("synthetic timestamp")
}

// The fixture helper keeps every ingest identity/version field explicit at
// call sites so synthetic cases remain self-documenting.
#[allow(clippy::too_many_arguments)]
fn event(
    workspace_id: Uuid,
    event_id: &str,
    team_id: &str,
    channel_id: &str,
    source_ts: &str,
    version: &str,
    source_kind: SourceKind,
    change: Change,
) -> IngestEvent {
    IngestEvent {
        workspace_id,
        event_id: event_id.to_owned(),
        source: SourceKey {
            team_id: team_id.to_owned(),
            channel_id: channel_id.to_owned(),
            ts: ts(source_ts),
        },
        source_kind,
        source_version: ts(version),
        change,
    }
}

fn upsert(text: &str, author_id: &str, thread_ts: Option<&str>, files: Vec<FileInput>) -> Change {
    Change::Upsert {
        text: text.to_owned(),
        author_id: author_id.to_owned(),
        thread_ts: thread_ts.map(ts),
        subtype: None,
        files,
        unresolved_files: Vec::new(),
    }
}

fn unresolved_import_fixture(db: &TestDb) -> (IngestPage, ImportPageMetadata) {
    let sha = "e".repeat(64);
    let id = format!("offline:{sha}:00000000");
    let timestamp = "1700000900.000001";
    let input = UnresolvedFileInput {
        slack_file_id: "F_SYN_UNRESOLVED".into(),
        name: Some("synthetic-known.txt".into()),
        mime_type: Some("text/plain".into()),
        size: Some(7),
        reason: UnresolvedFileReason::AccessLimited,
        lineage: AttachmentLineage {
            source_file_sha256: sha.clone(),
            record_index: 0,
            attachment_index: 0,
            parser_revision: "slack-standard-offline-v3".into(),
        },
    };
    let mut change = upsert("synthetic unresolved body", "U_SYN_A", None, vec![]);
    let Change::Upsert {
        unresolved_files, ..
    } = &mut change
    else {
        unreachable!()
    };
    unresolved_files.push(input.clone());
    let item = event(
        db.fixture.workspace_a,
        &id,
        "T_SYN_A",
        "C_SYN_A",
        timestamp,
        timestamp,
        SourceKind::Import,
        change,
    );
    let metadata = ImportPageMetadata {
        source_file_sha256: sha,
        parser_revision: input.lineage.parser_revision,
        source_name: "synthetic-unresolved.json".into(),
        observed_at: "2026-10-02T00:00:00Z".into(),
        workspace_id: db.fixture.workspace_a,
        channel_id: db.fixture.channel_a,
        source_kind: SourceKind::Import,
        first_source_ts: Some(ts(timestamp)),
        last_source_ts: Some(ts(timestamp)),
        records_seen: 1,
        events_emitted: 1,
        records_held: 0,
        event_ids: vec![id.clone()],
        held_by_reason: BTreeMap::new(),
        held_records: vec![],
        complete: false,
        partial: true,
        records_with_unresolved_attachments: 1,
        attachments_unresolved: 1,
        unresolved_attachments: vec![ImportUnresolvedAttachment {
            record_index: 0,
            event_id: id,
            attachment_index: 0,
            reason: input.reason,
        }],
    };
    (
        IngestPage {
            workspace_id: db.fixture.workspace_a,
            channel_id: db.fixture.channel_a,
            checkpoint_key: "synthetic-unresolved".into(),
            next_cursor: None,
            events: vec![item],
        },
        metadata,
    )
}

async fn unresolved_count(db: &TestDb) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM message_unresolved_files u JOIN messages m ON m.id = u.message_id WHERE m.workspace_id = $1")
        .bind(db.fixture.workspace_a).fetch_one(&db.owner).await.unwrap()
}

#[tokio::test]
#[ignore = "requires guarded disposable PostgreSQL owner/app roles; run serially"]
async fn unresolved_refs_replace_replay_stale_delete_and_never_download() {
    let db = setup().await;
    let (page, metadata) = unresolved_import_fixture(&db);
    assert_eq!(
        db.store
            .ingest_import_page(page.clone(), metadata.clone())
            .await
            .unwrap()
            .applied,
        1
    );
    assert_eq!(unresolved_count(&db).await, 1);
    let message_id: Uuid =
        sqlx::query_scalar("SELECT id FROM messages WHERE workspace_id = $1 AND source_ts = $2")
            .bind(db.fixture.workspace_a)
            .bind(page.events[0].source.ts.as_str())
            .fetch_one(&db.owner)
            .await
            .unwrap();
    let message = db
        .store
        .message(&db.auth_a, db.fixture.workspace_a, message_id)
        .await
        .unwrap();
    assert_eq!(message.body.text, "synthetic unresolved body");
    assert!(message.files.is_empty());
    assert_eq!(message.unresolved_files.len(), 1);
    let unresolved_id = message.unresolved_files[0].id;
    assert_eq!(
        message.unresolved_files[0].name.as_deref(),
        Some("synthetic-known.txt")
    );
    assert_eq!(
        db.store
            .message(&db.auth_b, db.fixture.workspace_a, message_id)
            .await
            .unwrap_err(),
        ArchiveError::NotFound
    );
    assert_eq!(
        db.store
            .file_metadata(&db.auth_a, db.fixture.workspace_a, unresolved_id)
            .await
            .unwrap_err(),
        ArchiveError::NotFound
    );
    assert_eq!(
        db.store
            .file_delivery_record(&db.auth_a, db.fixture.workspace_a, unresolved_id)
            .await
            .unwrap_err(),
        ArchiveError::NotFound
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM jobs WHERE workspace_id = $1 AND job_type = 'file_download'"
        )
        .bind(db.fixture.workspace_a)
        .fetch_one(&db.owner)
        .await
        .unwrap(),
        0
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT attachments_unresolved FROM import_page_reports WHERE source_file_sha256 = $1"
        )
        .bind(&metadata.source_file_sha256)
        .fetch_one(&db.owner)
        .await
        .unwrap(),
        1
    );
    assert_eq!(
        db.store
            .ingest_import_page(page.clone(), metadata)
            .await
            .unwrap()
            .duplicate,
        1
    );
    assert_eq!(
        db.store
            .message(&db.auth_a, db.fixture.workspace_a, message_id)
            .await
            .unwrap()
            .unresolved_files[0]
            .id,
        unresolved_id
    );

    let mut stale = page.events[0].clone();
    stale.event_id = "synthetic-unresolved-stale".into();
    stale.source_version = ts("1700000899.000001");
    assert_eq!(
        db.store.apply_event(stale).await.unwrap(),
        ApplyOutcome::Stale
    );
    assert_eq!(unresolved_count(&db).await, 1);
    let mut newer = page.events[0].clone();
    newer.event_id = "synthetic-unresolved-complete".into();
    newer.source_version = ts("1700000901.000001");
    newer.change = upsert(
        "synthetic complete edit",
        "U_SYN_A",
        None,
        vec![FileInput {
            slack_file_id: "F_SYN_UNRESOLVED".into(),
            name: "complete.txt".into(),
            mime_type: None,
            size: None,
        }],
    );
    assert_eq!(
        db.store.apply_event(newer).await.unwrap(),
        ApplyOutcome::Applied
    );
    assert_eq!(unresolved_count(&db).await, 0);
    let complete = db
        .store
        .message(&db.auth_a, db.fixture.workspace_a, message_id)
        .await
        .unwrap();
    assert_eq!(complete.files.len(), 1);
    assert_ne!(complete.files[0].id, unresolved_id);
    assert!(complete.unresolved_files.is_empty());
    assert_eq!(
        db.store
            .file_metadata(&db.auth_a, db.fixture.workspace_a, unresolved_id)
            .await
            .unwrap_err(),
        ArchiveError::NotFound
    );
    let mut unresolved_again = page.events[0].clone();
    unresolved_again.event_id = "synthetic-unresolved-again".into();
    unresolved_again.source_version = ts("1700000902.000001");
    assert_eq!(
        db.store
            .apply_event(unresolved_again.clone())
            .await
            .unwrap(),
        ApplyOutcome::Applied
    );
    assert_eq!(unresolved_count(&db).await, 1);
    let mut deleted = unresolved_again.clone();
    deleted.event_id = "synthetic-unresolved-delete".into();
    deleted.source_version = ts("1700000903.000001");
    deleted.change = Change::Delete;
    assert_eq!(
        db.store.apply_event(deleted).await.unwrap(),
        ApplyOutcome::Applied
    );
    assert_eq!(unresolved_count(&db).await, 0);
    unresolved_again.event_id = "synthetic-unresolved-after-delete".into();
    unresolved_again.source_version = ts("1700000904.000001");
    assert_eq!(
        db.store.apply_event(unresolved_again).await.unwrap(),
        ApplyOutcome::Tombstoned
    );
    assert_eq!(unresolved_count(&db).await, 0);
    let lease = db
        .store
        .claim_job(
            "synthetic-unresolved-purge",
            &["purge_message".into()],
            Duration::seconds(30),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        db.store
            .purge_message(lease.id, lease.lease_token)
            .await
            .unwrap()
            .unwrap()
            .status,
        PurgeStatus::Completed
    );
    assert_eq!(unresolved_count(&db).await, 0);
    assert_eq!(
        db.store
            .message(&db.auth_a, db.fixture.workspace_a, message_id)
            .await
            .unwrap_err(),
        ArchiveError::NotFound
    );
    assert_eq!(sqlx::query_scalar::<_, i64>("SELECT count(*) FROM import_unresolved_attachments d JOIN import_page_reports r ON r.id = d.report_id WHERE r.workspace_id = $1")
        .bind(db.fixture.workspace_a).fetch_one(&db.owner).await.unwrap(), 1);
}

#[tokio::test]
#[ignore = "requires guarded disposable PostgreSQL owner/app roles; run serially"]
async fn unresolved_same_version_conflict_scrubs_current_refs_until_newer_snapshot() {
    let db = setup().await;
    let (page, _) = unresolved_import_fixture(&db);
    let original = page.events[0].clone();
    assert_eq!(
        db.store.apply_event(original.clone()).await.unwrap(),
        ApplyOutcome::Applied
    );
    let mut reused_id = original.clone();
    let Change::Upsert {
        unresolved_files, ..
    } = &mut reused_id.change
    else {
        unreachable!()
    };
    unresolved_files[0].name = Some("reused-id-must-not-replace.txt".into());
    assert_eq!(
        db.store.apply_event(reused_id).await.unwrap(),
        ApplyOutcome::Uncertain
    );
    assert_eq!(sqlx::query_scalar::<_, String>("SELECT name FROM message_unresolved_files u JOIN messages m ON m.id = u.message_id WHERE m.workspace_id = $1")
        .bind(db.fixture.workspace_a).fetch_one(&db.owner).await.unwrap(), "synthetic-known.txt");
    let mut conflict = original.clone();
    conflict.event_id = "synthetic-unresolved-conflict".into();
    let Change::Upsert {
        unresolved_files, ..
    } = &mut conflict.change
    else {
        unreachable!()
    };
    unresolved_files[0].name = Some("different.txt".into());
    assert_eq!(
        db.store.apply_event(conflict.clone()).await.unwrap(),
        ApplyOutcome::Uncertain
    );
    assert_eq!(unresolved_count(&db).await, 0);
    assert_eq!(
        db.store.apply_event(conflict).await.unwrap(),
        ApplyOutcome::Uncertain
    );
    let mut equivalent = original.clone();
    equivalent.event_id = "synthetic-unresolved-equivalent-uncertain".into();
    assert_eq!(
        db.store.apply_event(equivalent).await.unwrap(),
        ApplyOutcome::Uncertain
    );
    assert_eq!(unresolved_count(&db).await, 0);
    let mut newer = original;
    newer.event_id = "synthetic-unresolved-conflict-recovery".into();
    newer.source_version = ts("1700000901.000001");
    assert_eq!(
        db.store.apply_event(newer).await.unwrap(),
        ApplyOutcome::Applied
    );
    assert_eq!(unresolved_count(&db).await, 1);
}

#[tokio::test]
#[ignore = "requires guarded disposable PostgreSQL owner/app roles; run serially"]
async fn unresolved_body_refs_audit_jobs_checkpoint_roll_back_together() {
    let db = setup().await;
    let (mut page, mut metadata) = unresolved_import_fixture(&db);
    let Change::Upsert {
        files,
        unresolved_files,
        ..
    } = &mut page.events[0].change
    else {
        unreachable!()
    };
    files.push(FileInput {
        slack_file_id: "F_SYN_MIXED_COMPLETE".into(),
        name: "synthetic-complete.txt".into(),
        mime_type: None,
        size: Some(3),
    });
    unresolved_files[0].lineage.attachment_index = 1;
    metadata.unresolved_attachments[0].attachment_index = 1;
    // Failure occurs after body, references, jobs, checkpoint, report and detail
    // have been written in the same transaction. Owner-only synthetic fault.
    sqlx::query("ALTER TABLE import_scope_pages ADD CONSTRAINT synthetic_unresolved_fault CHECK (NOT parser_partial) NOT VALID")
        .execute(&db.owner).await.unwrap();
    let result = db.store.ingest_import_page(page.clone(), metadata).await;
    sqlx::query("ALTER TABLE import_scope_pages DROP CONSTRAINT synthetic_unresolved_fault")
        .execute(&db.owner)
        .await
        .unwrap();
    assert_eq!(result.unwrap_err(), ArchiveError::Unavailable);
    assert_eq!(unresolved_count(&db).await, 0);
    for table in [
        "messages",
        "files",
        "event_inbox",
        "jobs",
        "ingest_checkpoints",
        "import_page_reports",
        "import_scopes",
    ] {
        // Fixed test-only table names; all supplied values remain bound.
        assert_eq!(
            sqlx::query_scalar::<_, i64>(&format!(
                "SELECT count(*) FROM {table} WHERE workspace_id = $1"
            ))
            .bind(db.fixture.workspace_a)
            .fetch_one(&db.owner)
            .await
            .unwrap(),
            0,
            "{table}"
        );
    }
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM import_unresolved_attachments")
            .fetch_one(&db.owner)
            .await
            .unwrap(),
        0
    );
    let (_, mut bad) = unresolved_import_fixture(&db);
    bad.unresolved_attachments[0].reason = UnresolvedFileReason::Deleted;
    assert!(matches!(
        db.store.ingest_import_page(page, bad).await,
        Err(ArchiveError::InvalidInput(_))
    ));
    assert_eq!(unresolved_count(&db).await, 0);
}

#[tokio::test]
#[ignore = "requires guarded disposable PostgreSQL owner/app roles; run serially"]
async fn unresolved_audit_cannot_be_rewritten_by_conflicting_replay() {
    let db = setup().await;
    let (page, metadata) = unresolved_import_fixture(&db);
    db.store
        .ingest_import_page(page.clone(), metadata.clone())
        .await
        .unwrap();
    let mut changed_page = page;
    let mut changed_metadata = metadata;
    let Change::Upsert {
        unresolved_files, ..
    } = &mut changed_page.events[0].change
    else {
        unreachable!()
    };
    unresolved_files[0].reason = UnresolvedFileReason::Deleted;
    changed_metadata.unresolved_attachments[0].reason = UnresolvedFileReason::Deleted;
    assert_eq!(
        db.store
            .ingest_import_page(changed_page, changed_metadata)
            .await
            .unwrap_err(),
        ArchiveError::InvalidInput("invalid_unresolved_audit")
    );
    assert_eq!(sqlx::query_scalar::<_, String>("SELECT reason FROM import_unresolved_attachments d JOIN import_page_reports r ON r.id = d.report_id WHERE r.workspace_id = $1")
        .bind(db.fixture.workspace_a).fetch_one(&db.owner).await.unwrap(), "access_limited");
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT state FROM event_inbox WHERE workspace_id = $1")
            .bind(db.fixture.workspace_a)
            .fetch_one(&db.owner)
            .await
            .unwrap(),
        "processed"
    );
    assert_eq!(unresolved_count(&db).await, 1);
}

#[tokio::test]
#[ignore = "requires guarded disposable PostgreSQL owner/app roles; run serially"]
async fn unresolved_identical_snapshot_from_another_export_is_duplicate_with_new_audit() {
    let db = setup().await;
    let (page, metadata) = unresolved_import_fixture(&db);
    assert_eq!(
        db.store
            .ingest_import_page(page.clone(), metadata.clone())
            .await
            .unwrap()
            .applied,
        1
    );
    let before = sqlx::query("SELECT u.id, u.message_id FROM message_unresolved_files u JOIN messages m ON m.id = u.message_id WHERE m.workspace_id = $1")
        .bind(db.fixture.workspace_a).fetch_one(&db.owner).await.unwrap();
    let ref_id: Uuid = before.try_get("id").unwrap();
    let message_id: Uuid = before.try_get("message_id").unwrap();
    let mut second_page = page.clone();
    let mut second_metadata = metadata.clone();
    let second_sha = "f".repeat(64);
    let second_revision = "synthetic-parser-reobservation-v4";
    second_page.checkpoint_key = "synthetic-unresolved-other-export".into();
    second_page.events[0].event_id = "synthetic-unresolved-other-export-row-1".into();
    let Change::Upsert {
        unresolved_files, ..
    } = &mut second_page.events[0].change
    else {
        unreachable!()
    };
    unresolved_files[0].lineage.source_file_sha256 = second_sha.clone();
    unresolved_files[0].lineage.record_index = 1;
    unresolved_files[0].lineage.parser_revision = second_revision.into();
    second_metadata.source_file_sha256 = second_sha.clone();
    second_metadata.parser_revision = second_revision.into();
    second_metadata.source_name = "synthetic-other-export.json".into();
    second_metadata.records_seen = 2;
    second_metadata.records_held = 1;
    second_metadata
        .held_by_reason
        .insert("invalid_record".into(), 1);
    second_metadata.held_records.push(ImportHeldRecord {
        record_index: 0,
        event_id: None,
        reason: "invalid_record".into(),
    });
    second_metadata.event_ids[0] = second_page.events[0].event_id.clone();
    second_metadata.unresolved_attachments[0].event_id = second_page.events[0].event_id.clone();
    second_metadata.unresolved_attachments[0].record_index = 1;
    assert_ne!(
        page.events[0].stable_hash(),
        second_page.events[0].stable_hash()
    );
    let report = db
        .store
        .ingest_import_page(second_page, second_metadata)
        .await
        .unwrap();
    assert_eq!(report.duplicate, 1);
    assert_eq!(report.uncertain, 0);
    let message = db
        .store
        .message(&db.auth_a, db.fixture.workspace_a, message_id)
        .await
        .unwrap();
    assert_eq!(message.state, "visible");
    assert_eq!(message.body.text, "synthetic unresolved body");
    assert_eq!(message.unresolved_files[0].id, ref_id);
    let current = sqlx::query("SELECT source_file_sha256, record_index, parser_revision FROM message_unresolved_files WHERE id = $1")
        .bind(ref_id).fetch_one(&db.owner).await.unwrap();
    assert_eq!(
        current.try_get::<String, _>("source_file_sha256").unwrap(),
        metadata.source_file_sha256
    );
    assert_eq!(current.try_get::<i64, _>("record_index").unwrap(), 0);
    assert_eq!(
        current.try_get::<String, _>("parser_revision").unwrap(),
        metadata.parser_revision
    );
    let evidence = sqlx::query("SELECT d.record_index, d.reason, r.parser_revision, r.attachments_unresolved, p.duplicate FROM import_unresolved_attachments d JOIN import_page_reports r ON r.id = d.report_id JOIN import_scope_pages p ON p.report_id = r.id WHERE r.workspace_id = $1 AND r.source_file_sha256 = $2")
        .bind(db.fixture.workspace_a).bind(second_sha).fetch_one(&db.owner).await.unwrap();
    assert_eq!(evidence.try_get::<i64, _>("record_index").unwrap(), 1);
    assert_eq!(
        evidence.try_get::<String, _>("reason").unwrap(),
        "access_limited"
    );
    assert_eq!(
        evidence.try_get::<String, _>("parser_revision").unwrap(),
        second_revision
    );
    assert_eq!(
        evidence
            .try_get::<i64, _>("attachments_unresolved")
            .unwrap(),
        1
    );
    assert_eq!(evidence.try_get::<i64, _>("duplicate").unwrap(), 1);
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM jobs WHERE workspace_id = $1 AND job_type = 'file_download'"
        )
        .bind(db.fixture.workspace_a)
        .fetch_one(&db.owner)
        .await
        .unwrap(),
        0
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM import_page_reports WHERE workspace_id = $1"
        )
        .bind(db.fixture.workspace_a)
        .fetch_one(&db.owner)
        .await
        .unwrap(),
        2
    );
}

#[tokio::test]
#[ignore = "requires guarded disposable PostgreSQL owner/app roles; run serially"]
async fn unresolved_refs_do_not_enrich_from_other_workspace_complete_files() {
    let db = setup().await;
    let (page, _) = unresolved_import_fixture(&db);
    let mut complete = page.events[0].clone();
    complete.event_id = "synthetic-complete-other-workspace".into();
    complete.change = upsert(
        "synthetic complete",
        "U_SYN_A",
        None,
        vec![FileInput {
            slack_file_id: "F_SYN_UNRESOLVED".into(),
            name: "never-copy-this.txt".into(),
            mime_type: Some("text/plain".into()),
            size: Some(99),
        }],
    );
    assert_eq!(
        db.store.apply_event(complete).await.unwrap(),
        ApplyOutcome::Applied
    );
    let mut unresolved = page.events[0].clone();
    unresolved.workspace_id = db.fixture.workspace_b;
    unresolved.source.team_id = "T_SYN_B".into();
    unresolved.source.channel_id = "C_SYN_B".into();
    let Change::Upsert {
        unresolved_files,
        author_id,
        ..
    } = &mut unresolved.change
    else {
        unreachable!()
    };
    *author_id = "U_SYN_B".into();
    unresolved_files[0].name = None;
    unresolved_files[0].mime_type = None;
    unresolved_files[0].size = None;
    assert_eq!(
        db.store.apply_event(unresolved).await.unwrap(),
        ApplyOutcome::Applied
    );
    let id: Uuid =
        sqlx::query_scalar("SELECT id FROM messages WHERE workspace_id = $1 AND source_ts = $2")
            .bind(db.fixture.workspace_b)
            .bind(page.events[0].source.ts.as_str())
            .fetch_one(&db.owner)
            .await
            .unwrap();
    let message = db
        .store
        .message(&db.auth_b, db.fixture.workspace_b, id)
        .await
        .unwrap();
    assert!(message.files.is_empty());
    let file = &message.unresolved_files[0];
    assert_eq!(
        (file.name.as_ref(), file.mime_type.as_ref(), file.size),
        (None, None, None)
    );
    assert_eq!(
        db.store
            .message(&db.auth_a, db.fixture.workspace_b, id)
            .await
            .unwrap_err(),
        ArchiveError::NotFound
    );
    assert_eq!(
        db.store
            .file_metadata(&db.auth_b, db.fixture.workspace_b, file.id)
            .await
            .unwrap_err(),
        ArchiveError::NotFound
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM jobs WHERE workspace_id = $1 AND job_type = 'file_download'"
        )
        .bind(db.fixture.workspace_b)
        .fetch_one(&db.owner)
        .await
        .unwrap(),
        0
    );
}

async fn ingest_fixture_a(db: &TestDb, checkpoint_key: &str) -> archive_core::IngestReport {
    let events = db
        .fixture
        .events
        .iter()
        .filter(|event| event.workspace_id == db.fixture.workspace_a)
        .cloned()
        .collect();
    db.store
        .ingest_page(IngestPage {
            workspace_id: db.fixture.workspace_a,
            channel_id: db.fixture.channel_a,
            checkpoint_key: checkpoint_key.to_owned(),
            next_cursor: Some("synthetic-next".to_owned()),
            events,
        })
        .await
        .expect("synthetic fixture page")
}

async fn message_row(owner: &PgPool, workspace_id: Uuid, source_ts: &str) -> DbMessage {
    let row = sqlx::query(
        "SELECT id, content_version, content_hash, state
         FROM messages WHERE workspace_id = $1 AND source_ts = $2",
    )
    .bind(workspace_id)
    .bind(source_ts)
    .fetch_one(owner)
    .await
    .expect("synthetic message row");
    DbMessage {
        id: row.try_get("id").expect("message id"),
        content_version: row.try_get("content_version").expect("content version"),
        content_hash: row.try_get("content_hash").expect("content hash"),
        state: row.try_get("state").expect("message state"),
    }
}

async fn claim_embedding_for(store: &PgStore, message_id: Uuid) -> JobLease {
    for _ in 0..32 {
        let lease = store
            .claim_job(
                "synthetic-embedding-worker",
                &["embedding".to_owned()],
                Duration::seconds(30),
            )
            .await
            .expect("claim embedding job")
            .expect("an embedding job must be queued");
        if lease.message_id == Some(message_id) {
            return lease;
        }
        // The helper drains other synthetic jobs so each assertion can target
        // a known message without exposing a production-only claim-by-id API.
        assert!(
            store
                .complete_job(lease.id, lease.lease_token)
                .await
                .expect("drain unrelated synthetic embedding job")
        );
    }
    panic!("target embedding job was not claimable");
}

async fn claim_embedding_for_model(
    store: &PgStore,
    message_id: Uuid,
    model_name: &str,
) -> JobLease {
    for _ in 0..32 {
        let lease = store
            .claim_job(
                "synthetic-real-worker",
                &["embedding".to_owned()],
                Duration::seconds(30),
            )
            .await
            .expect("claim model embedding job")
            .expect("a model embedding job must be queued");
        if lease.message_id == Some(message_id)
            && lease.payload.get("model_name").and_then(Value::as_str) == Some(model_name)
        {
            return lease;
        }
        assert!(
            store
                .complete_job(lease.id, lease.lease_token)
                .await
                .expect("drain unrelated model embedding job")
        );
    }
    panic!("target model embedding job was not claimable");
}

fn expired_cursor(raw: &str) -> String {
    let (body, _) = raw.split_once('.').expect("opaque cursor format");
    let bytes = URL_SAFE_NO_PAD.decode(body).expect("cursor body");
    let mut value: Value = serde_json::from_slice(&bytes).expect("cursor JSON");
    value["x"] = json!(0);
    let body = serde_json::to_vec(&value).expect("cursor JSON encoding");
    let mut mac = HmacSha256::new_from_slice(&CURSOR_KEY).expect("cursor HMAC");
    mac.update(&body);
    let signature = mac.finalize().into_bytes();
    format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(body),
        URL_SAFE_NO_PAD.encode(signature)
    )
}

#[tokio::test]
#[ignore = "requires dedicated synthetic PostgreSQL"]
async fn postgres_ingest_is_atomic_monotonic_and_thread_safe() {
    let db = setup().await;
    let f = &db.fixture;
    let child = f
        .events
        .iter()
        .find(|event| event.event_id == "evt-child-before-parent")
        .cloned()
        .expect("fixture child");
    let parent = f
        .events
        .iter()
        .find(|event| event.event_id == "evt-parent")
        .cloned()
        .expect("fixture parent");
    assert_eq!(
        db.store.apply_event(child).await.unwrap(),
        ApplyOutcome::Applied
    );
    assert_eq!(
        db.store.apply_event(parent).await.unwrap(),
        ApplyOutcome::Applied
    );
    let fixture_report = ingest_fixture_a(&db, "fixture-a").await;
    // Child and parent were applied once before the page to exercise the
    // parent-late path; their inbox deliveries are page duplicates.
    assert_eq!(fixture_report.applied, 4);
    assert_eq!(fixture_report.duplicate, 3);
    assert_eq!(fixture_report.stale, 1);
    assert_eq!(fixture_report.tombstoned, 1);
    assert_eq!(fixture_report.uncertain, 0);

    let report = sqlx::query(
        "SELECT next_cursor, committed_boundary FROM ingest_checkpoints
         WHERE workspace_id = $1 AND channel_id = $2 AND checkpoint_key = 'fixture-a'",
    )
    .bind(f.workspace_a)
    .bind(f.channel_a)
    .fetch_one(&db.owner)
    .await
    .expect("checkpoint");
    assert_eq!(
        report
            .try_get::<Option<String>, _>("next_cursor")
            .unwrap()
            .as_deref(),
        Some("synthetic-next")
    );
    assert_eq!(
        report
            .try_get::<Option<String>, _>("committed_boundary")
            .unwrap()
            .as_deref(),
        Some("1700000005.000001")
    );
    let parent_row = message_row(&db.owner, f.workspace_a, "1700000000.000001").await;
    let parent_message = db
        .store
        .message(&db.auth_a, f.workspace_a, parent_row.id)
        .await
        .unwrap();
    assert_eq!(parent_message.body.text, "合成スレッドの編集後本文");
    assert!(parent_message.source.thread_ts.is_none());
    let reply_row = message_row(&db.owner, f.workspace_a, "1700000000.000002").await;
    let thread = db
        .store
        .thread(
            &db.auth_a,
            f.workspace_a,
            reply_row.id,
            PageRequest {
                limit: 20,
                cursor: None,
            },
        )
        .await
        .unwrap();
    assert!(thread.parent.is_some());
    assert_eq!(thread.replies.items.len(), 1);
    assert!(!thread.parent_missing);
    assert_eq!(
        thread.replies.items[0].source.thread_ts.as_deref(),
        Some("1700000000.000001")
    );
    assert_eq!(parent_message.thread.stored_reply_count, 1);

    // This fixture's delete is intentionally the first observation of its
    // source key.  A sticky tombstone is therefore allowed to have no
    // message row at all; if an older row existed, it must be deleted and
    // remain unreadable.
    let deleted_row =
        sqlx::query("SELECT id, state FROM messages WHERE workspace_id = $1 AND source_ts = $2")
            .bind(f.workspace_a)
            .bind("1700000000.000003")
            .fetch_optional(&db.owner)
            .await
            .unwrap();
    if let Some(deleted_row) = deleted_row {
        let deleted_id: Uuid = deleted_row.try_get("id").unwrap();
        assert_eq!(
            deleted_row.try_get::<String, _>("state").unwrap(),
            "deleted"
        );
        assert_eq!(
            db.store
                .message(&db.auth_a, f.workspace_a, deleted_id)
                .await,
            Err(ArchiveError::NotFound)
        );
    }
    assert_eq!(parent_row.content_version, "1700000001.000001");
    assert!(
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM deletion_tombstones WHERE workspace_id = $1 AND source_ts = $2)",
        )
        .bind(f.workspace_a)
        .bind("1700000000.000003")
        .fetch_one(&db.owner)
        .await
        .unwrap()
    );

    let rollback_good = event(
        f.workspace_a,
        "rollback-good",
        "T_SYN_A",
        "C_SYN_A",
        "1700000020.000001",
        "1700000020.000001",
        SourceKind::History,
        upsert("must rollback", "U_SYN_A", None, Vec::new()),
    );
    let rollback_bad = event(
        f.workspace_a,
        "rollback-bad",
        "T_SYN_A",
        "C_NOT_ALLOWLISTED",
        "1700000020.000002",
        "1700000020.000002",
        SourceKind::History,
        upsert("must also rollback", "U_SYN_A", None, Vec::new()),
    );
    assert_eq!(
        db.store
            .ingest_page(IngestPage {
                workspace_id: f.workspace_a,
                channel_id: f.channel_a,
                checkpoint_key: "rollback-page".to_owned(),
                next_cursor: Some("should-not-commit".to_owned()),
                events: vec![rollback_good, rollback_bad],
            })
            .await,
        Err(ArchiveError::InvalidInput("source_identity"))
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM event_inbox WHERE workspace_id = $1 AND event_id IN ('rollback-good', 'rollback-bad')",
        )
        .bind(f.workspace_a)
        .fetch_one(&db.owner)
        .await
        .unwrap(),
        0
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM messages WHERE workspace_id = $1 AND source_ts = '1700000020.000001'",
        )
        .bind(f.workspace_a)
        .fetch_one(&db.owner)
        .await
        .unwrap(),
        0
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM ingest_checkpoints WHERE workspace_id = $1 AND checkpoint_key = 'rollback-page'",
        )
        .bind(f.workspace_a)
        .fetch_one(&db.owner)
        .await
        .unwrap(),
        0
    );

    let conflict_one = event(
        f.workspace_a,
        "same-event-id",
        "T_SYN_A",
        "C_SYN_A",
        "1700000030.000001",
        "1700000030.000001",
        SourceKind::Event,
        upsert("first payload", "U_SYN_A", None, Vec::new()),
    );
    let conflict_two = event(
        f.workspace_a,
        "same-event-id",
        "T_SYN_A",
        "C_SYN_A",
        "1700000030.000002",
        "1700000030.000002",
        SourceKind::Event,
        upsert("conflicting payload", "U_SYN_A", None, Vec::new()),
    );
    assert_eq!(
        db.store.apply_event(conflict_one).await.unwrap(),
        ApplyOutcome::Applied
    );
    assert_eq!(
        db.store.apply_event(conflict_two).await.unwrap(),
        ApplyOutcome::Uncertain
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>(
            "SELECT state FROM event_inbox WHERE workspace_id = $1 AND event_id = 'same-event-id'",
        )
        .bind(f.workspace_a)
        .fetch_one(&db.owner)
        .await
        .unwrap(),
        "uncertain"
    );

    let same_version_one = event(
        f.workspace_a,
        "same-version-one",
        "T_SYN_A",
        "C_SYN_A",
        "1700000031.000001",
        "1700000031.000001",
        SourceKind::History,
        upsert("same-version body A", "U_SYN_A", None, Vec::new()),
    );
    let same_version_two = event(
        f.workspace_a,
        "same-version-two",
        "T_SYN_A",
        "C_SYN_A",
        "1700000031.000001",
        "1700000031.000001",
        SourceKind::History,
        upsert("same-version body B", "U_SYN_A", None, Vec::new()),
    );
    assert_eq!(
        db.store.apply_event(same_version_one).await.unwrap(),
        ApplyOutcome::Applied
    );
    assert_eq!(
        db.store.apply_event(same_version_two).await.unwrap(),
        ApplyOutcome::Uncertain
    );
    let uncertain_row = message_row(&db.owner, f.workspace_a, "1700000031.000001").await;
    assert_eq!(uncertain_row.state, "uncertain");
    assert_eq!(
        db.store
            .message(&db.auth_a, f.workspace_a, uncertain_row.id)
            .await,
        Err(ArchiveError::NotFound)
    );

    let same_ts_upsert = event(
        f.workspace_a,
        "concurrent-upsert",
        "T_SYN_A",
        "C_SYN_A",
        "1700000040.000001",
        "1700000040.000001",
        SourceKind::Event,
        upsert("concurrent body", "U_SYN_A", None, Vec::new()),
    );
    let same_ts_delete = event(
        f.workspace_a,
        "concurrent-delete",
        "T_SYN_A",
        "C_SYN_A",
        "1700000040.000001",
        "1700000041.000001",
        SourceKind::Event,
        Change::Delete,
    );
    let barrier = std::sync::Arc::new(Barrier::new(3));
    let first_store = db.store.clone();
    let first_barrier = barrier.clone();
    let first = tokio::spawn(async move {
        first_barrier.wait().await;
        first_store.apply_event(same_ts_upsert).await
    });
    let second_store = db.store.clone();
    let second_barrier = barrier.clone();
    let second = tokio::spawn(async move {
        second_barrier.wait().await;
        second_store.apply_event(same_ts_delete).await
    });
    barrier.wait().await;
    assert!(first.await.unwrap().is_ok());
    assert!(second.await.unwrap().is_ok());
    let concurrent_row = sqlx::query(
        "SELECT id, state FROM messages WHERE workspace_id = $1 AND source_ts = '1700000040.000001'",
    )
    .bind(f.workspace_a)
    .fetch_optional(&db.owner)
    .await
    .unwrap();
    if let Some(row) = concurrent_row {
        let message_id: Uuid = row.try_get("id").unwrap();
        assert_eq!(row.try_get::<String, _>("state").unwrap(), "deleted");
        assert_eq!(
            db.store
                .message(&db.auth_a, f.workspace_a, message_id)
                .await,
            Err(ArchiveError::NotFound)
        );
    }
    assert!(
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM deletion_tombstones WHERE workspace_id = $1 AND source_ts = '1700000040.000001')",
        )
        .bind(f.workspace_a)
        .fetch_one(&db.owner)
        .await
        .unwrap()
    );

    let self_root = event(
        f.workspace_a,
        "self-root",
        "T_SYN_A",
        "C_SYN_A",
        "1700000050.000001",
        "1700000050.000001",
        SourceKind::Event,
        upsert(
            "Slack parent self root",
            "U_SYN_A",
            Some("1700000050.000001"),
            Vec::new(),
        ),
    );
    assert_eq!(
        db.store.apply_event(self_root).await.unwrap(),
        ApplyOutcome::Applied
    );
    let self_root_row = message_row(&db.owner, f.workspace_a, "1700000050.000001").await;
    let self_root_message = db
        .store
        .message(&db.auth_a, f.workspace_a, self_root_row.id)
        .await
        .unwrap();
    assert!(self_root_message.source.thread_ts.is_none());
    let timeline = db
        .store
        .messages(
            &db.auth_a,
            f.workspace_a,
            f.channel_a,
            PageRequest {
                limit: 200,
                cursor: None,
            },
        )
        .await
        .unwrap();
    assert!(
        timeline
            .items
            .iter()
            .any(|message| message.id == self_root_row.id)
    );
}

#[tokio::test]
#[ignore = "requires dedicated synthetic PostgreSQL"]
async fn postgres_viewing_requires_public_kind_even_for_active_fresh_members() {
    let db = setup().await;
    let f = &db.fixture;
    let _ = ingest_fixture_a(&db, "kind-gate-fixture").await;
    let page = || PageRequest {
        limit: 10,
        cursor: None,
    };
    let visible = db
        .store
        .channels(&db.auth_a, f.workspace_a, page())
        .await
        .unwrap();
    assert_eq!(visible.items.len(), 1);
    let visible_messages = db
        .store
        .messages(&db.auth_a, f.workspace_a, f.channel_a, page())
        .await
        .unwrap();
    assert!(!visible_messages.items.is_empty());

    // Without the workspace policy the owner cannot mark a channel private.
    assert!(
        sqlx::query("UPDATE channels SET kind = 'private' WHERE id = $1")
            .bind(f.channel_a)
            .execute(&db.owner)
            .await
            .is_err(),
        "private kind must be refused while the private policy is absent"
    );

    // The membership stays active and fresh; only the kind changes. Any kind
    // other than 'public' or an enabled 'private' must stay hidden.
    for kind in ["unknown", "future_kind"] {
        sqlx::query("UPDATE channels SET kind = $2 WHERE id = $1")
            .bind(f.channel_a)
            .bind(kind)
            .execute(&db.owner)
            .await
            .unwrap();
        // A hidden channel is either an error (NotFound) or an empty page.
        let hidden = db.store.channels(&db.auth_a, f.workspace_a, page()).await;
        assert!(
            !matches!(&hidden, Ok(listed) if !listed.items.is_empty()),
            "channel listed for kind {kind}"
        );
        let hidden_messages = db
            .store
            .messages(&db.auth_a, f.workspace_a, f.channel_a, page())
            .await;
        assert!(
            hidden_messages.is_err() || hidden_messages.unwrap().items.is_empty(),
            "messages visible for kind {kind}"
        );
    }

    sqlx::query("UPDATE channels SET kind = 'public' WHERE id = $1")
        .bind(f.channel_a)
        .execute(&db.owner)
        .await
        .unwrap();
    let restored = db
        .store
        .channels(&db.auth_a, f.workspace_a, page())
        .await
        .unwrap();
    assert_eq!(restored.items.len(), 1);
}

// Private channels (migration 0022). A workspace's private policy is an owner
// switch (default off). A channel becomes kind='private' only through the
// discovery registration writer, which these tests drive with a synthetic
// transport. None of the identifiers below is a real Slack identifier.
const ADMIT_TEAM: &str = "TSYNADMIT0001";
const ADMIT_CHANNEL: &str = "CSYNADMIT0001";
const ADMIT_ISOLATED: &str = "CSYNISO00001";

async fn conform_fixture_ids(owner: &PgPool, f: &SyntheticFixture) {
    sqlx::query("UPDATE workspaces SET slack_team_id = $2 WHERE id = $1")
        .bind(f.workspace_a)
        .bind(ADMIT_TEAM)
        .execute(owner)
        .await
        .expect("conform synthetic team id");
    sqlx::query("UPDATE channels SET slack_channel_id = $2 WHERE id = $1")
        .bind(f.channel_a)
        .bind(ADMIT_CHANNEL)
        .execute(owner)
        .await
        .expect("conform synthetic channel id");
    sqlx::query("UPDATE channels SET slack_channel_id = $2 WHERE id = $1")
        .bind(isolated_channel_id(f))
        .bind(ADMIT_ISOLATED)
        .execute(owner)
        .await
        .expect("conform synthetic isolated channel id");
}

async fn set_channel_kind(owner: &PgPool, channel: Uuid, kind: &str) {
    sqlx::query("UPDATE channels SET kind = $2 WHERE id = $1")
        .bind(channel)
        .bind(kind)
        .execute(owner)
        .await
        .expect("owner sets channel kind");
}

async fn set_private_policy(owner: &PgPool, workspace: Uuid, enabled: bool) {
    sqlx::query(
        "INSERT INTO private_channel_policies (workspace_id, enabled) VALUES ($1, $2)
         ON CONFLICT (workspace_id) DO UPDATE SET enabled = EXCLUDED.enabled, set_at = now()",
    )
    .bind(workspace)
    .bind(enabled)
    .execute(owner)
    .await
    .expect("owner sets the private channel policy");
}

async fn set_policy_on(conn: &mut sqlx::PgConnection, workspace: Uuid, enabled: bool) {
    sqlx::query(
        "INSERT INTO private_channel_policies (workspace_id, enabled) VALUES ($1, $2)
         ON CONFLICT (workspace_id) DO UPDATE SET enabled = EXCLUDED.enabled, set_at = now()",
    )
    .bind(workspace)
    .bind(enabled)
    .execute(conn)
    .await
    .expect("owner sets the private channel policy in the test transaction");
}

async fn kind_of(owner: &PgPool, workspace: Uuid, slack_channel_id: &str) -> Option<String> {
    sqlx::query_scalar(
        "SELECT kind FROM channels WHERE workspace_id = $1 AND slack_channel_id = $2",
    )
    .bind(workspace)
    .bind(slack_channel_id)
    .fetch_optional(owner)
    .await
    .expect("read channel kind")
}

async fn target_enabled(owner: &PgPool, workspace: Uuid, slack_channel_id: &str) -> Option<bool> {
    sqlx::query_scalar(
        "SELECT t.enabled FROM collection_targets t
         JOIN channels c ON c.workspace_id = t.workspace_id AND c.id = t.channel_id
         WHERE c.workspace_id = $1 AND c.slack_channel_id = $2",
    )
    .bind(workspace)
    .bind(slack_channel_id)
    .fetch_optional(owner)
    .await
    .expect("read collection target")
}

async fn listed_channel_count(
    store: &PgStore,
    auth: &archive_core::AuthContext,
    workspace: Uuid,
) -> Result<usize, ArchiveError> {
    store
        .channels(
            auth,
            workspace,
            PageRequest {
                limit: 10,
                cursor: None,
            },
        )
        .await
        .map(|page| page.items.len())
}

async fn listed_message_count(
    store: &PgStore,
    auth: &archive_core::AuthContext,
    workspace: Uuid,
    channel: Uuid,
) -> Result<usize, ArchiveError> {
    store
        .messages(
            auth,
            workspace,
            channel,
            PageRequest {
                limit: 10,
                cursor: None,
            },
        )
        .await
        .map(|page| page.items.len())
}

/// Hidden means an empty page or NotFound. Any other error is a failure, so a
/// broken query cannot pass as "hidden".
fn hidden(result: &Result<usize, ArchiveError>) -> bool {
    matches!(result, Ok(0) | Err(ArchiveError::NotFound))
}

/// Dedicated synthetic workspace for the private-channel tests. Its IDs are
/// shaped like production so the DB guard accepts them. Only the disposable test
/// database ever contains it; reset_fixture removes it.
fn private_workspace_id() -> Uuid {
    Uuid::from_u128(0xdddd_0001)
}

struct PrivateSeed {
    workspace: Uuid,
    private_channel: Uuid,
    outsider_channel: Uuid,
}

/// Principal A is an active, fresh participant of `private_channel`. Principal B
/// is an active, fresh participant of `outsider_channel` only. Both channels start
/// public so a message can be ingested through the normal public path.
async fn seed_private_workspace(db: &TestDb) -> PrivateSeed {
    let owner = &db.owner;
    let seed = PrivateSeed {
        workspace: private_workspace_id(),
        private_channel: Uuid::from_u128(0xdddd_0002),
        outsider_channel: Uuid::from_u128(0xdddd_0003),
    };
    sqlx::query(
        "INSERT INTO workspaces (id, slack_team_id, display_name, state, policy_generation)
         VALUES ($1, $2, 'Synthetic Private Workspace', 'enabled', 0)",
    )
    .bind(seed.workspace)
    .bind(ADMIT_TEAM)
    .execute(owner)
    .await
    .expect("seed private workspace");
    sqlx::query(
        "INSERT INTO slack_users (workspace_id, slack_user_id, display_name, deleted)
         VALUES ($1, 'U_PRIV_A', 'Synthetic Private A', false),
                ($1, 'U_PRIV_OUT', 'Synthetic Private Outsider', false)",
    )
    .bind(seed.workspace)
    .execute(owner)
    .await
    .expect("seed private-workspace Slack users");
    sqlx::query(
        "INSERT INTO slack_identity_links (id, principal_id, workspace_id, slack_user_id, verified_at)
         VALUES ($1, $2, $3, 'U_PRIV_A', now()),
                ($4, $5, $3, 'U_PRIV_OUT', now())",
    )
    .bind(Uuid::from_u128(0xdddd_0004))
    .bind(db.fixture.principal_a)
    .bind(seed.workspace)
    .bind(Uuid::from_u128(0xdddd_0005))
    .bind(db.fixture.principal_b)
    .execute(owner)
    .await
    .expect("seed private-workspace identity links");
    sqlx::query(
        "INSERT INTO channels (id, workspace_id, slack_channel_id, name, kind, collected)
         VALUES ($1, $3, $4, 'synthetic-private', 'public', true),
                ($2, $3, $5, 'synthetic-outsider', 'public', true)",
    )
    .bind(seed.private_channel)
    .bind(seed.outsider_channel)
    .bind(seed.workspace)
    .bind(ADMIT_CHANNEL)
    .bind(ADMIT_ISOLATED)
    .execute(owner)
    .await
    .expect("seed private-workspace channels");
    sqlx::query(
        "INSERT INTO collection_targets (workspace_id, channel_id, approved_scope, enabled)
         VALUES ($1, $2, 'messages', true), ($1, $3, 'messages', true)",
    )
    .bind(seed.workspace)
    .bind(seed.private_channel)
    .bind(seed.outsider_channel)
    .execute(owner)
    .await
    .expect("seed private-workspace collection targets");
    sqlx::query(
        "INSERT INTO memberships
            (workspace_id, channel_id, slack_user_id, state, checked_at, fresh_until, generation, source)
         VALUES ($1, $2, 'U_PRIV_A', 'active', now(), now() + interval '1 day', 0, 'synthetic'),
                ($1, $3, 'U_PRIV_OUT', 'active', now(), now() + interval '1 day', 0, 'synthetic')",
    )
    .bind(seed.workspace)
    .bind(seed.private_channel)
    .bind(seed.outsider_channel)
    .execute(owner)
    .await
    .expect("seed private-workspace memberships");
    seed
}

#[tokio::test]
#[ignore = "requires dedicated synthetic PostgreSQL"]
async fn postgres_private_channel_is_visible_only_to_bot_member_active_fresh_participants() {
    let db = setup().await;
    let p = seed_private_workspace(&db).await;
    let (auth_a, auth_b) = (&db.auth_a, &db.auth_b);
    // One message is ingested while the channel is still public, through the
    // normal ingest path. The channel then turns private.
    let events = vec![event(
        p.workspace,
        "private-evt-1",
        ADMIT_TEAM,
        ADMIT_CHANNEL,
        "1760000001.000100",
        "1760000001.000100",
        SourceKind::History,
        upsert("synthetic private body", "U_PRIV_A", None, Vec::new()),
    )];
    db.store
        .ingest_page(IngestPage {
            workspace_id: p.workspace,
            channel_id: p.private_channel,
            checkpoint_key: "private-visibility-fixture".to_owned(),
            next_cursor: Some("synthetic-next".to_owned()),
            events,
        })
        .await
        .expect("public ingest before the channel turns private");

    // Public baseline: A lists and reads the channel; B lists only its own channel.
    assert_eq!(
        listed_channel_count(&db.store, auth_a, p.workspace).await,
        Ok(1)
    );
    assert_eq!(
        listed_message_count(&db.store, auth_a, p.workspace, p.private_channel).await,
        Ok(1)
    );
    assert_eq!(
        listed_channel_count(&db.store, auth_b, p.workspace).await,
        Ok(1)
    );
    assert!(hidden(
        &listed_message_count(&db.store, auth_b, p.workspace, p.private_channel).await
    ));

    // Policy off (the default): the owner cannot mark the channel private.
    assert!(
        sqlx::query("UPDATE channels SET kind = 'private' WHERE id = $1")
            .bind(p.private_channel)
            .execute(&db.owner)
            .await
            .is_err()
    );

    // Policy on: the channel is private, and only its active, fresh participant
    // sees it. The non-participant still sees only its own public channel.
    set_private_policy(&db.owner, p.workspace, true).await;
    set_channel_kind(&db.owner, p.private_channel, "private").await;
    assert_eq!(
        listed_channel_count(&db.store, auth_a, p.workspace).await,
        Ok(1)
    );
    assert_eq!(
        listed_message_count(&db.store, auth_a, p.workspace, p.private_channel).await,
        Ok(1)
    );
    assert_eq!(
        listed_channel_count(&db.store, auth_b, p.workspace).await,
        Ok(1)
    );
    assert!(hidden(
        &listed_message_count(&db.store, auth_b, p.workspace, p.private_channel).await
    ));

    // A stale membership hides it; an inactive membership hides it; each restores.
    sqlx::query(
        "UPDATE memberships SET fresh_until = now() - interval '1 minute'
         WHERE workspace_id = $1 AND channel_id = $2 AND slack_user_id = 'U_PRIV_A'",
    )
    .bind(p.workspace)
    .bind(p.private_channel)
    .execute(&db.owner)
    .await
    .unwrap();
    assert!(hidden(
        &listed_channel_count(&db.store, auth_a, p.workspace).await
    ));
    assert!(hidden(
        &listed_message_count(&db.store, auth_a, p.workspace, p.private_channel).await
    ));
    sqlx::query(
        "UPDATE memberships SET fresh_until = now() + interval '1 day'
         WHERE workspace_id = $1 AND channel_id = $2 AND slack_user_id = 'U_PRIV_A'",
    )
    .bind(p.workspace)
    .bind(p.private_channel)
    .execute(&db.owner)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE memberships SET state = 'inactive'
         WHERE workspace_id = $1 AND channel_id = $2 AND slack_user_id = 'U_PRIV_A'",
    )
    .bind(p.workspace)
    .bind(p.private_channel)
    .execute(&db.owner)
    .await
    .unwrap();
    assert!(hidden(
        &listed_channel_count(&db.store, auth_a, p.workspace).await
    ));
    sqlx::query(
        "UPDATE memberships SET state = 'active'
         WHERE workspace_id = $1 AND channel_id = $2 AND slack_user_id = 'U_PRIV_A'",
    )
    .bind(p.workspace)
    .bind(p.private_channel)
    .execute(&db.owner)
    .await
    .unwrap();
    assert_eq!(
        listed_channel_count(&db.store, auth_a, p.workspace).await,
        Ok(1)
    );

    // Turning the policy off retires the private channel: the kind becomes
    // 'unknown', its target is disabled, and a membership written by the sync
    // (source slack-membership-sync-v1) becomes inactive through the 0013 trigger.
    sqlx::query(
        "UPDATE memberships SET source = 'slack-membership-sync-v1'
         WHERE workspace_id = $1 AND channel_id = $2 AND slack_user_id = 'U_PRIV_A'",
    )
    .bind(p.workspace)
    .bind(p.private_channel)
    .execute(&db.owner)
    .await
    .unwrap();
    set_private_policy(&db.owner, p.workspace, false).await;
    assert!(hidden(
        &listed_channel_count(&db.store, auth_a, p.workspace).await
    ));
    assert_eq!(
        kind_of(&db.owner, p.workspace, ADMIT_CHANNEL)
            .await
            .as_deref(),
        Some("unknown")
    );
    assert_eq!(
        target_enabled(&db.owner, p.workspace, ADMIT_CHANNEL).await,
        Some(false)
    );
    let state: String = sqlx::query_scalar(
        "SELECT state FROM memberships
         WHERE workspace_id = $1 AND channel_id = $2 AND slack_user_id = 'U_PRIV_A'",
    )
    .bind(p.workspace)
    .bind(p.private_channel)
    .fetch_one(&db.owner)
    .await
    .unwrap();
    assert_eq!(state, "inactive");

    // Re-enabling the policy does not revive the channel by itself: the kind
    // stays 'unknown' until a complete discovery registers it again.
    set_private_policy(&db.owner, p.workspace, true).await;
    assert!(hidden(
        &listed_channel_count(&db.store, auth_a, p.workspace).await
    ));
    // The public outsider channel is unaffected throughout.
    assert_eq!(
        listed_channel_count(&db.store, auth_b, p.workspace).await,
        Ok(1)
    );
}

#[tokio::test]
#[ignore = "requires dedicated synthetic PostgreSQL"]
async fn postgres_private_policy_guards_refuse_unsafe_writes_and_predicate_is_exact() {
    let db = setup().await;
    let p = seed_private_workspace(&db).await;
    let owner = &db.owner;
    let app = db.store.pool();

    // Policy absent: no kind='private' on insert or update, by any role path.
    assert!(
        sqlx::query("UPDATE channels SET kind = 'private' WHERE id = $1")
            .bind(p.private_channel)
            .execute(owner)
            .await
            .is_err()
    );
    assert!(
        sqlx::query(
            "INSERT INTO channels (id, workspace_id, slack_channel_id, name, kind, collected)
             VALUES ($1, $2, 'CSYNNEWPRIV01', 'x', 'private', true)"
        )
        .bind(Uuid::from_u128(0xdddd_0009))
        .bind(p.workspace)
        .execute(app)
        .await
        .is_err(),
        "the application cannot create a private channel while the policy is absent"
    );

    set_private_policy(owner, p.workspace, true).await;
    // Legacy G-prefixed private IDs are refused even with the policy on.
    assert!(
        sqlx::query(
            "UPDATE channels SET slack_channel_id = 'G0PRIVATE01', kind = 'private' WHERE id = $1"
        )
        .bind(p.private_channel)
        .execute(owner)
        .await
        .is_err()
    );
    // A conforming ID with the policy on is accepted.
    set_channel_kind(owner, p.private_channel, "private").await;
    set_channel_kind(owner, p.private_channel, "public").await;

    // The application cannot change the switch, and nobody can delete it or move it.
    assert!(
        sqlx::query("UPDATE private_channel_policies SET enabled = false WHERE workspace_id = $1")
            .bind(p.workspace)
            .execute(app)
            .await
            .is_err(),
        "the application cannot change the private policy"
    );
    assert!(
        sqlx::query(
            "INSERT INTO private_channel_policies (workspace_id, enabled) VALUES ($1, true)"
        )
        .bind(Uuid::from_u128(0xdddd_0010))
        .execute(app)
        .await
        .is_err(),
        "the application cannot create a policy row"
    );
    assert!(
        sqlx::query("DELETE FROM private_channel_policies WHERE workspace_id = $1")
            .bind(p.workspace)
            .execute(owner)
            .await
            .is_err(),
        "no role may delete a policy row"
    );
    assert!(
        sqlx::query(
            "UPDATE private_channel_policies SET workspace_id = $1 WHERE workspace_id = $2"
        )
        .bind(Uuid::from_u128(0xdddd_0011))
        .bind(p.workspace)
        .execute(owner)
        .await
        .is_err(),
        "a policy row cannot move to another workspace"
    );

    // The predicate is exact: only 'public', and 'private' under an enabled policy.
    let workspace = p.workspace;
    let admitted = |kind: &'static str| {
        let app = app.clone();
        async move {
            sqlx::query_scalar::<_, bool>("SELECT public.channel_kind_admitted($1, $2)")
                .bind(workspace)
                .bind(kind)
                .fetch_one(&app)
                .await
                .unwrap()
        }
    };
    assert!(admitted("public").await);
    assert!(admitted("private").await, "enabled policy admits private");
    assert!(!admitted("unknown").await);
    assert!(!admitted("future_kind").await);
    assert!(!admitted("Private").await);
    set_private_policy(owner, p.workspace, false).await;
    assert!(admitted("public").await);
    assert!(
        !admitted("private").await,
        "disabled policy admits no private"
    );
}

#[tokio::test]
#[ignore = "requires dedicated synthetic PostgreSQL"]
async fn postgres_private_policy_change_invalidates_existing_cursors() {
    let db = setup().await;
    let f = &db.fixture;
    let isolated = isolated_channel_id(f);
    conform_fixture_ids(&db.owner, f).await;
    set_private_policy(&db.owner, f.workspace_a, true).await;
    set_channel_kind(&db.owner, f.channel_a, "private").await;
    // A second visible channel makes a one-item page return a cursor.
    sqlx::query(
        "INSERT INTO memberships
            (workspace_id, channel_id, slack_user_id, state, checked_at, fresh_until, generation, source)
         VALUES ($1, $2, 'U_SYN_A', 'active', now(), now() + interval '1 day', 0, 'synthetic')",
    )
    .bind(f.workspace_a)
    .bind(isolated)
    .execute(&db.owner)
    .await
    .unwrap();
    let page = || PageRequest {
        limit: 1,
        cursor: None,
    };
    let cursor = db
        .store
        .channels(&db.auth_a, f.workspace_a, page())
        .await
        .unwrap()
        .next_cursor
        .expect("two visible channels give a cursor");
    let same_state = db
        .store
        .channels(
            &db.auth_a,
            f.workspace_a,
            PageRequest {
                limit: 1,
                cursor: Some(cursor.clone()),
            },
        )
        .await;
    assert!(same_state.is_ok(), "unchanged state must accept its cursor");

    // Switching the policy off changes what A may see, so the old cursor is stale.
    set_private_policy(&db.owner, f.workspace_a, false).await;
    assert_eq!(
        db.store
            .channels(
                &db.auth_a,
                f.workspace_a,
                PageRequest {
                    limit: 1,
                    cursor: Some(cursor),
                },
            )
            .await,
        Err(ArchiveError::CursorStale)
    );
}

#[tokio::test]
#[ignore = "requires dedicated synthetic PostgreSQL"]
async fn postgres_private_policy_flip_alone_stales_existing_cursors() {
    // No private channel exists here: the switch itself must change what a
    // cursor was issued for, so an old cursor cannot survive a policy flip.
    let db = setup().await;
    let f = &db.fixture;
    let isolated = isolated_channel_id(f);
    conform_fixture_ids(&db.owner, f).await;
    sqlx::query(
        "INSERT INTO memberships
            (workspace_id, channel_id, slack_user_id, state, checked_at, fresh_until, generation, source)
         VALUES ($1, $2, 'U_SYN_A', 'active', now(), now() + interval '1 day', 0, 'synthetic')",
    )
    .bind(f.workspace_a)
    .bind(isolated)
    .execute(&db.owner)
    .await
    .unwrap();
    let page = || PageRequest {
        limit: 1,
        cursor: None,
    };
    let cursor = db
        .store
        .channels(&db.auth_a, f.workspace_a, page())
        .await
        .unwrap()
        .next_cursor
        .expect("two visible channels give a cursor");
    set_private_policy(&db.owner, f.workspace_a, true).await;
    assert_eq!(
        db.store
            .channels(
                &db.auth_a,
                f.workspace_a,
                PageRequest {
                    limit: 1,
                    cursor: Some(cursor),
                },
            )
            .await,
        Err(ArchiveError::CursorStale)
    );
}

const ADMISSION_INSERT_SQL: &str = "INSERT INTO public_collection_target_admissions
    (workspace_id, channel_id, slack_team_id, slack_channel_id, mapping_evidence_hash,
     collection_plan_sha256, channel_kind, ordinary_public, collector_member, checked_at, fresh_until)
    VALUES ($1, $2, $3, $4, $5, $6, $7, true, true, now(), now() + interval '1 day')";

async fn admission_insert(
    conn: &mut sqlx::PgConnection,
    workspace: Uuid,
    channel: Uuid,
    slack_channel_id: &str,
    kind: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(ADMISSION_INSERT_SQL)
        .bind(workspace)
        .bind(channel)
        .bind(ADMIT_TEAM)
        .bind(slack_channel_id)
        .bind("a".repeat(64))
        .bind("b".repeat(64))
        .bind(kind)
        .execute(conn)
        .await
        .map(|_| ())
}

async fn admission_gate(
    conn: &mut sqlx::PgConnection,
    workspace: Uuid,
    channel: Uuid,
    slack_channel_id: &str,
    kind: &str,
) -> bool {
    sqlx::query_scalar(archive_adapters::PUBLIC_COLLECTOR_ADMISSION_GATE_SQL)
        .bind(workspace)
        .bind(channel)
        .bind(ADMIT_TEAM)
        .bind(slack_channel_id)
        .bind("a".repeat(64))
        .bind("b".repeat(64))
        .bind(kind)
        .fetch_one(conn)
        .await
        .expect("admission gate query")
}

/// A private channel is approved through the same owner admission table as a public
/// one. The approved kind must match the channel row, and private needs the enabled
/// policy at every write and every use. The whole test is one transaction that is
/// rolled back, because admission rows cannot be deleted and must not outlive it.
#[tokio::test]
#[ignore = "requires dedicated synthetic PostgreSQL"]
async fn postgres_private_admission_uses_the_public_gate_with_kind_and_policy() {
    let db = setup().await;
    let p = seed_private_workspace(&db).await;
    let mut tx = db
        .owner
        .begin()
        .await
        .expect("begin rolled-back admission test");

    // Policy absent: a private admission and a private kind are both refused.
    let mut sp = (&mut tx).begin().await.unwrap();
    assert!(
        admission_insert(
            &mut sp,
            p.workspace,
            p.private_channel,
            ADMIT_CHANNEL,
            "private"
        )
        .await
        .is_err()
    );
    sp.rollback().await.unwrap();
    let mut sp = (&mut tx).begin().await.unwrap();
    assert!(
        sqlx::query("UPDATE channels SET kind = 'private' WHERE id = $1")
            .bind(p.private_channel)
            .execute(&mut *sp)
            .await
            .is_err(),
        "private kind without the policy"
    );
    sp.rollback().await.unwrap();

    // The public path is unchanged while the policy is absent.
    admission_insert(
        &mut tx,
        p.workspace,
        p.outsider_channel,
        ADMIT_ISOLATED,
        "public",
    )
    .await
    .expect("public admission is unaffected by the policy");
    assert!(
        admission_gate(
            &mut tx,
            p.workspace,
            p.outsider_channel,
            ADMIT_ISOLATED,
            "public"
        )
        .await
    );

    // Enable the policy, then the channel is private, then its admission is private.
    set_policy_on(&mut tx, p.workspace, true).await;
    sqlx::query("UPDATE channels SET kind = 'private' WHERE id = $1")
        .bind(p.private_channel)
        .execute(&mut *tx)
        .await
        .expect("policy on: channel becomes private");
    let mut sp = (&mut tx).begin().await.unwrap();
    assert!(
        admission_insert(
            &mut sp,
            p.workspace,
            p.private_channel,
            ADMIT_CHANNEL,
            "public"
        )
        .await
        .is_err(),
        "a public admission cannot approve a private row"
    );
    sp.rollback().await.unwrap();
    admission_insert(
        &mut tx,
        p.workspace,
        p.private_channel,
        ADMIT_CHANNEL,
        "private",
    )
    .await
    .expect("private admission with the policy on and kind private");
    assert!(
        admission_gate(
            &mut tx,
            p.workspace,
            p.private_channel,
            ADMIT_CHANNEL,
            "private"
        )
        .await
    );
    assert!(
        !admission_gate(
            &mut tx,
            p.workspace,
            p.private_channel,
            ADMIT_CHANNEL,
            "public"
        )
        .await,
        "the gate requires the exact approved kind"
    );
    // A public approval never covers the same row after that row became private.
    sqlx::query("UPDATE channels SET kind = 'private' WHERE id = $1")
        .bind(p.outsider_channel)
        .execute(&mut *tx)
        .await
        .expect("policy on: the public-approved row may become private");
    assert!(
        !admission_gate(
            &mut tx,
            p.workspace,
            p.outsider_channel,
            ADMIT_ISOLATED,
            "public"
        )
        .await,
        "a public approval does not cover a row that became private"
    );
    sqlx::query("UPDATE channels SET kind = 'public' WHERE id = $1")
        .bind(p.outsider_channel)
        .execute(&mut *tx)
        .await
        .expect("restore the public row");

    // The approved kind is immutable.
    let mut sp = (&mut tx).begin().await.unwrap();
    assert!(
        sqlx::query(
            "UPDATE public_collection_target_admissions SET channel_kind = 'public'
             WHERE workspace_id = $1 AND channel_id = $2",
        )
        .bind(p.workspace)
        .bind(p.private_channel)
        .execute(&mut *sp)
        .await
        .is_err(),
        "channel_kind is part of the immutable binding"
    );
    sp.rollback().await.unwrap();

    // Disabling the policy retires the private channel at once, in the same transaction.
    set_policy_on(&mut tx, p.workspace, false).await;
    let kind: String = sqlx::query_scalar("SELECT kind FROM channels WHERE id = $1")
        .bind(p.private_channel)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert_eq!(kind, "unknown", "switch off demotes private channels");
    assert!(
        !admission_gate(
            &mut tx,
            p.workspace,
            p.private_channel,
            ADMIT_CHANNEL,
            "private"
        )
        .await,
        "a private admission is not usable with the switch off"
    );
    assert!(
        admission_gate(
            &mut tx,
            p.workspace,
            p.outsider_channel,
            ADMIT_ISOLATED,
            "public"
        )
        .await,
        "the public admission stays usable"
    );
    let mut sp = (&mut tx).begin().await.unwrap();
    assert!(
        admission_insert(
            &mut sp,
            p.workspace,
            p.outsider_channel,
            ADMIT_ISOLATED,
            "private"
        )
        .await
        .is_err(),
        "no new private admission with the switch off"
    );
    sp.rollback().await.unwrap();
    tx.rollback().await.expect("roll back the admission test");
}

#[tokio::test]
#[ignore = "requires dedicated synthetic PostgreSQL"]
async fn postgres_authorization_search_files_and_cursors_are_bound() {
    let db = setup().await;
    let f = &db.fixture;
    let _ = ingest_fixture_a(&db, "authz-fixture").await;
    let b_event = f
        .events
        .iter()
        .find(|event| event.workspace_id == f.workspace_b)
        .cloned()
        .expect("fixture workspace B event");
    assert_eq!(
        db.store.apply_event(b_event).await.unwrap(),
        ApplyOutcome::Applied
    );
    let b_message_row = message_row(&db.owner, f.workspace_b, "1700000010.000001").await;
    let channels_a = db
        .store
        .channels(
            &db.auth_a,
            f.workspace_a,
            PageRequest {
                limit: 10,
                cursor: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(channels_a.items.len(), 1);
    assert_eq!(channels_a.items[0].id, f.channel_a);
    let channels_b = db
        .store
        .channels(
            &db.auth_b,
            f.workspace_b,
            PageRequest {
                limit: 10,
                cursor: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(channels_b.items.len(), 1);
    assert_eq!(
        db.store
            .messages(
                &db.auth_b,
                f.workspace_b,
                f.channel_b,
                PageRequest {
                    limit: 10,
                    cursor: None
                }
            )
            .await
            .unwrap()
            .items
            .len(),
        1
    );
    assert_eq!(
        db.store
            .message(&db.auth_a, f.workspace_b, b_message_row.id)
            .await,
        Err(ArchiveError::NotFound)
    );
    assert_eq!(
        db.store
            .search(
                &db.auth_a,
                f.workspace_b,
                SearchRequest {
                    query: "別workspace".to_owned(),
                    mode: SearchMode::Literal,
                    channel_ids: Vec::new(),
                    sender_ids: Vec::new(),
                    from: None,
                    to: None,
                    limit: 20,
                    cursor: None
                }
            )
            .await,
        Err(ArchiveError::NotFound)
    );
    assert_eq!(
        db.store
            .status(&db.auth_b, f.workspace_b)
            .await
            .unwrap()
            .message_count,
        1
    );
    assert_eq!(
        db.store
            .channels(
                &db.auth_b,
                f.workspace_a,
                PageRequest {
                    limit: 10,
                    cursor: None
                }
            )
            .await,
        Err(ArchiveError::NotFound)
    );
    assert_eq!(
        db.store.status(&db.auth_b, f.workspace_a).await,
        Err(ArchiveError::NotFound)
    );
    assert_eq!(
        db.store
            .channels(
                &db.auth_a,
                isolated_channel_id(f),
                PageRequest {
                    limit: 10,
                    cursor: None
                }
            )
            .await,
        Err(ArchiveError::NotFound)
    );

    let literal = ["日本語", "%_", "\\"].join(" ");
    let literal_event = event(
        f.workspace_a,
        "literal-japanese",
        "T_SYN_A",
        "C_SYN_A",
        "1700000060.000001",
        "1700000060.000001",
        SourceKind::Event,
        upsert(&format!("{literal} の本文"), "U_SYN_A", None, Vec::new()),
    );
    db.store.apply_event(literal_event).await.unwrap();
    let search = db
        .store
        .search(
            &db.auth_a,
            f.workspace_a,
            SearchRequest {
                query: literal.clone(),
                mode: SearchMode::Literal,
                channel_ids: vec![f.channel_a],
                sender_ids: vec!["U_SYN_A".to_owned()],
                from: Some(DateTime::<Utc>::from_timestamp(1_700_000_059, 0).unwrap()),
                to: Some(DateTime::<Utc>::from_timestamp(1_700_000_061, 0).unwrap()),
                limit: 20,
                cursor: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(search.items.len(), 1);
    assert_eq!(
        search.items[0].message.body.text,
        format!("{literal} の本文")
    );
    assert_eq!(
        db.store
            .search(
                &db.auth_a,
                f.workspace_a,
                SearchRequest {
                    query: "not-visible".to_owned(),
                    mode: SearchMode::Literal,
                    channel_ids: vec![f.channel_b],
                    sender_ids: Vec::new(),
                    from: None,
                    to: None,
                    limit: 20,
                    cursor: None
                }
            )
            .await,
        Err(ArchiveError::NotFound)
    );
    assert_eq!(
        db.store
            .search(
                &db.auth_a,
                f.workspace_a,
                SearchRequest {
                    query: literal,
                    mode: SearchMode::Semantic,
                    channel_ids: Vec::new(),
                    sender_ids: Vec::new(),
                    from: None,
                    to: None,
                    limit: 20,
                    cursor: None
                }
            )
            .await,
        Err(ArchiveError::SemanticUnavailable)
    );

    let file_row =
        sqlx::query("SELECT id FROM files WHERE workspace_id = $1 AND slack_file_id = 'F_SYN_001'")
            .bind(f.workspace_a)
            .fetch_one(&db.owner)
            .await
            .expect("synthetic file");
    let file_id: Uuid = file_row.try_get("id").unwrap();
    sqlx::query("UPDATE files SET state = 'ready' WHERE id = $1")
        .bind(file_id)
        .execute(&db.owner)
        .await
        .unwrap();
    assert_eq!(
        db.store
            .file_metadata(&db.auth_a, f.workspace_a, file_id)
            .await
            .unwrap()
            .state,
        "ready"
    );
    assert_eq!(
        db.store
            .file_metadata(&db.auth_b, f.workspace_b, file_id)
            .await,
        Err(ArchiveError::NotFound)
    );
    let file_edit = event(
        f.workspace_a,
        "file-removed-by-edit",
        "T_SYN_A",
        "C_SYN_A",
        "1700000004.000001",
        "1700000065.000001",
        SourceKind::Event,
        upsert("添付を撤回した編集", "U_SYN_BOT", None, Vec::new()),
    );
    assert_eq!(
        db.store.apply_event(file_edit).await.unwrap(),
        ApplyOutcome::Applied
    );
    assert_eq!(
        db.store
            .file_metadata(&db.auth_a, f.workspace_a, file_id)
            .await,
        Err(ArchiveError::NotFound)
    );
    assert!(
        db.store
            .message(
                &db.auth_a,
                f.workspace_a,
                message_row(&db.owner, f.workspace_a, "1700000004.000001")
                    .await
                    .id
            )
            .await
            .unwrap()
            .files
            .is_empty()
    );

    let cursor_page = db
        .store
        .channels(
            &db.auth_a,
            f.workspace_a,
            PageRequest {
                limit: 1,
                cursor: None,
            },
        )
        .await
        .unwrap();
    let cursor = cursor_page.next_cursor.expect("one-channel page cursor");
    assert_eq!(
        db.store
            .channels(
                &db.auth_b,
                f.workspace_b,
                PageRequest {
                    limit: 1,
                    cursor: Some(cursor.clone())
                }
            )
            .await,
        Err(ArchiveError::InvalidInput("invalid_cursor"))
    );
    assert_eq!(
        db.store
            .messages(
                &db.auth_a,
                f.workspace_a,
                f.channel_a,
                PageRequest {
                    limit: 1,
                    cursor: Some(cursor.clone())
                }
            )
            .await,
        Err(ArchiveError::InvalidInput("invalid_cursor"))
    );
    assert_eq!(
        db.store
            .channels(
                &db.auth_a,
                f.workspace_a,
                PageRequest {
                    limit: 1,
                    cursor: Some(expired_cursor(&cursor))
                }
            )
            .await,
        Err(ArchiveError::CursorStale)
    );
    sqlx::query("UPDATE workspaces SET policy_generation = policy_generation + 1 WHERE id = $1")
        .bind(f.workspace_a)
        .execute(&db.owner)
        .await
        .unwrap();
    assert_eq!(
        db.store
            .channels(
                &db.auth_a,
                f.workspace_a,
                PageRequest {
                    limit: 1,
                    cursor: Some(cursor)
                }
            )
            .await,
        Err(ArchiveError::CursorStale)
    );

    sqlx::query("UPDATE workspaces SET policy_generation = 0 WHERE id = $1")
        .bind(f.workspace_a)
        .execute(&db.owner)
        .await
        .unwrap();
    // A generation change on a second membership must invalidate the cursor
    // even when it is not the maximum individual generation.
    let membership_cursor = db
        .store
        .channels(
            &db.auth_a,
            f.workspace_a,
            PageRequest {
                limit: 1,
                cursor: None,
            },
        )
        .await
        .unwrap()
        .next_cursor
        .expect("membership generation cursor");
    let isolated = isolated_channel_id(f);
    sqlx::query(
        "INSERT INTO memberships
            (workspace_id, channel_id, slack_user_id, state, checked_at, fresh_until, generation, source)
         VALUES ($1, $2, 'U_SYN_A', 'active', now(), now() + interval '1 day', 1, 'synthetic-cursor-test')",
    )
    .bind(f.workspace_a)
    .bind(isolated)
    .execute(&db.owner)
    .await
    .unwrap();
    assert_eq!(
        db.store
            .channels(
                &db.auth_a,
                f.workspace_a,
                PageRequest {
                    limit: 1,
                    cursor: Some(membership_cursor)
                }
            )
            .await,
        Err(ArchiveError::CursorStale)
    );
    sqlx::query("DELETE FROM memberships WHERE workspace_id = $1 AND channel_id = $2 AND slack_user_id = 'U_SYN_A'")
        .bind(f.workspace_a)
        .bind(isolated)
        .execute(&db.owner)
        .await
        .unwrap();
    sqlx::query("UPDATE principals SET status = 'disabled' WHERE id = $1")
        .bind(f.principal_a)
        .execute(&db.owner)
        .await
        .unwrap();
    assert_eq!(
        db.store.authenticate(TOKEN_A).await,
        Err(ArchiveError::Unauthenticated)
    );
    sqlx::query("UPDATE principals SET status = 'enabled' WHERE id = $1")
        .bind(f.principal_a)
        .execute(&db.owner)
        .await
        .unwrap();
    sqlx::query("UPDATE sessions SET revoked_at = now() WHERE principal_id = $1")
        .bind(f.principal_a)
        .execute(&db.owner)
        .await
        .unwrap();
    assert_eq!(
        db.store.authenticate(TOKEN_A).await,
        Err(ArchiveError::Unauthenticated)
    );
    sqlx::query("UPDATE sessions SET revoked_at = NULL WHERE principal_id = $1")
        .bind(f.principal_a)
        .execute(&db.owner)
        .await
        .unwrap();
    sqlx::query("UPDATE memberships SET fresh_until = now() - interval '1 second' WHERE workspace_id = $1 AND channel_id = $2")
        .bind(f.workspace_a)
        .bind(f.channel_a)
        .execute(&db.owner)
        .await
        .unwrap();
    assert_eq!(
        db.store
            .channels(
                &db.auth_a,
                f.workspace_a,
                PageRequest {
                    limit: 10,
                    cursor: None
                }
            )
            .await,
        Err(ArchiveError::NotFound)
    );
    sqlx::query("UPDATE memberships SET fresh_until = now() + interval '1 day' WHERE workspace_id = $1 AND channel_id = $2")
        .bind(f.workspace_a)
        .bind(f.channel_a)
        .execute(&db.owner)
        .await
        .unwrap();
    sqlx::query("UPDATE slack_users SET deleted = true WHERE workspace_id = $1 AND slack_user_id = 'U_SYN_A'")
        .bind(f.workspace_a)
        .execute(&db.owner)
        .await
        .unwrap();
    assert_eq!(
        db.store
            .channels(
                &db.auth_a,
                f.workspace_a,
                PageRequest {
                    limit: 10,
                    cursor: None
                }
            )
            .await,
        Err(ArchiveError::NotFound)
    );
    sqlx::query("UPDATE slack_users SET deleted = false WHERE workspace_id = $1 AND slack_user_id = 'U_SYN_A'")
        .bind(f.workspace_a)
        .execute(&db.owner)
        .await
        .unwrap();

    // Keep a second authorized synthetic channel so that disabling or
    // expiring the primary channel still exercises cursor invalidation rather
    // than only the resource-not-found boundary.
    sqlx::query(
        "INSERT INTO slack_identity_links
            (id, principal_id, workspace_id, slack_user_id, verified_at)
         VALUES ($1, $2, $3, 'U_SYN_BOT', now())",
    )
    .bind(Uuid::from_u128(0xaaaa_0004))
    .bind(f.principal_a)
    .bind(f.workspace_a)
    .execute(&db.owner)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO memberships
            (workspace_id, channel_id, slack_user_id, state, checked_at, fresh_until, generation, source)
         VALUES ($1, $2, 'U_SYN_BOT', 'active', now(), now() + interval '1 day', 0, 'synthetic-cursor-test')",
    )
    .bind(f.workspace_a)
    .bind(isolated)
    .execute(&db.owner)
    .await
    .unwrap();

    let collection_cursor = db
        .store
        .channels(
            &db.auth_a,
            f.workspace_a,
            PageRequest {
                limit: 1,
                cursor: None,
            },
        )
        .await
        .unwrap()
        .next_cursor
        .expect("collection policy cursor");
    sqlx::query(
        "UPDATE collection_targets SET enabled = false
         WHERE workspace_id = $1 AND channel_id = $2",
    )
    .bind(f.workspace_a)
    .bind(f.channel_a)
    .execute(&db.owner)
    .await
    .unwrap();
    assert_eq!(
        db.store
            .channels(
                &db.auth_a,
                f.workspace_a,
                PageRequest {
                    limit: 1,
                    cursor: Some(collection_cursor),
                },
            )
            .await,
        Err(ArchiveError::CursorStale)
    );
    sqlx::query(
        "UPDATE collection_targets SET enabled = true
         WHERE workspace_id = $1 AND channel_id = $2",
    )
    .bind(f.workspace_a)
    .bind(f.channel_a)
    .execute(&db.owner)
    .await
    .unwrap();

    let collected_cursor = db
        .store
        .channels(
            &db.auth_a,
            f.workspace_a,
            PageRequest {
                limit: 1,
                cursor: None,
            },
        )
        .await
        .unwrap()
        .next_cursor
        .expect("channel collection cursor");
    sqlx::query("UPDATE channels SET collected = false WHERE id = $1")
        .bind(f.channel_a)
        .execute(&db.owner)
        .await
        .unwrap();
    assert_eq!(
        db.store
            .channels(
                &db.auth_a,
                f.workspace_a,
                PageRequest {
                    limit: 1,
                    cursor: Some(collected_cursor),
                },
            )
            .await,
        Err(ArchiveError::CursorStale)
    );
    sqlx::query("UPDATE channels SET collected = true WHERE id = $1")
        .bind(f.channel_a)
        .execute(&db.owner)
        .await
        .unwrap();

    let membership_state_cursor = db
        .store
        .channels(
            &db.auth_a,
            f.workspace_a,
            PageRequest {
                limit: 1,
                cursor: None,
            },
        )
        .await
        .unwrap()
        .next_cursor
        .expect("membership state cursor");
    sqlx::query(
        "UPDATE memberships SET state = 'inactive'
         WHERE workspace_id = $1 AND channel_id = $2 AND slack_user_id = 'U_SYN_A'",
    )
    .bind(f.workspace_a)
    .bind(f.channel_a)
    .execute(&db.owner)
    .await
    .unwrap();
    assert_eq!(
        db.store
            .channels(
                &db.auth_a,
                f.workspace_a,
                PageRequest {
                    limit: 1,
                    cursor: Some(membership_state_cursor),
                },
            )
            .await,
        Err(ArchiveError::CursorStale)
    );
    sqlx::query(
        "UPDATE memberships SET state = 'active'
         WHERE workspace_id = $1 AND channel_id = $2 AND slack_user_id = 'U_SYN_A'",
    )
    .bind(f.workspace_a)
    .bind(f.channel_a)
    .execute(&db.owner)
    .await
    .unwrap();

    let freshness_cursor = db
        .store
        .channels(
            &db.auth_a,
            f.workspace_a,
            PageRequest {
                limit: 1,
                cursor: None,
            },
        )
        .await
        .unwrap()
        .next_cursor
        .expect("membership freshness cursor");
    sqlx::query(
        "UPDATE memberships SET fresh_until = now() - interval '1 second'
         WHERE workspace_id = $1 AND channel_id = $2 AND slack_user_id = 'U_SYN_A'",
    )
    .bind(f.workspace_a)
    .bind(f.channel_a)
    .execute(&db.owner)
    .await
    .unwrap();
    assert_eq!(
        db.store
            .channels(
                &db.auth_a,
                f.workspace_a,
                PageRequest {
                    limit: 1,
                    cursor: Some(freshness_cursor),
                },
            )
            .await,
        Err(ArchiveError::CursorStale)
    );
    sqlx::query(
        "UPDATE memberships SET fresh_until = now() + interval '1 day'
         WHERE workspace_id = $1 AND channel_id = $2 AND slack_user_id = 'U_SYN_A'",
    )
    .bind(f.workspace_a)
    .bind(f.channel_a)
    .execute(&db.owner)
    .await
    .unwrap();

    let deleted_identity_cursor = db
        .store
        .channels(
            &db.auth_a,
            f.workspace_a,
            PageRequest {
                limit: 1,
                cursor: None,
            },
        )
        .await
        .unwrap()
        .next_cursor
        .expect("linked user deletion cursor");
    sqlx::query(
        "UPDATE slack_users SET deleted = true
         WHERE workspace_id = $1 AND slack_user_id = 'U_SYN_A'",
    )
    .bind(f.workspace_a)
    .execute(&db.owner)
    .await
    .unwrap();
    assert_eq!(
        db.store
            .channels(
                &db.auth_a,
                f.workspace_a,
                PageRequest {
                    limit: 1,
                    cursor: Some(deleted_identity_cursor),
                },
            )
            .await,
        Err(ArchiveError::CursorStale)
    );
    sqlx::query(
        "UPDATE slack_users SET deleted = false
         WHERE workspace_id = $1 AND slack_user_id = 'U_SYN_A'",
    )
    .bind(f.workspace_a)
    .execute(&db.owner)
    .await
    .unwrap();
    sqlx::query(
        "DELETE FROM memberships
         WHERE workspace_id = $1 AND channel_id = $2 AND slack_user_id = 'U_SYN_BOT'",
    )
    .bind(f.workspace_a)
    .bind(isolated)
    .execute(&db.owner)
    .await
    .unwrap();
    sqlx::query(
        "DELETE FROM slack_identity_links
         WHERE workspace_id = $1 AND slack_user_id = 'U_SYN_BOT'",
    )
    .bind(f.workspace_a)
    .execute(&db.owner)
    .await
    .unwrap();
}

#[tokio::test]
#[ignore = "requires dedicated synthetic PostgreSQL"]
async fn postgres_import_audit_is_atomic_metadata_only_and_idempotent() {
    let db = setup().await;
    let f = &db.fixture;
    let source_ts = "1700000300.000001";
    let import_event = event(
        f.workspace_a,
        "offline:synthetic-page-event-1",
        "T_SYN_A",
        "C_SYN_A",
        source_ts,
        source_ts,
        SourceKind::Import,
        upsert(
            "synthetic offline audit message",
            "U_SYN_A",
            None,
            Vec::new(),
        ),
    );
    let page = IngestPage {
        workspace_id: f.workspace_a,
        channel_id: f.channel_a,
        checkpoint_key: "offline:synthetic-audit".to_owned(),
        next_cursor: None,
        events: vec![import_event.clone()],
    };
    let metadata = ImportPageMetadata {
        source_file_sha256: "a".repeat(64),
        parser_revision: "synthetic-import-parser-v1".to_owned(),
        source_name: "synthetic/import/day.json".to_owned(),
        observed_at: "2026-09-21T00:00:00Z".to_owned(),
        workspace_id: f.workspace_a,
        channel_id: f.channel_a,
        source_kind: SourceKind::Import,
        first_source_ts: Some(ts(source_ts)),
        last_source_ts: Some(ts(source_ts)),
        records_seen: 1,
        events_emitted: 1,
        records_held: 0,
        records_with_unresolved_attachments: 0,
        attachments_unresolved: 0,
        unresolved_attachments: Vec::new(),
        event_ids: vec![import_event.event_id.clone()],
        held_by_reason: BTreeMap::new(),
        held_records: Vec::new(),
        complete: true,
        partial: false,
    };
    let first = db
        .store
        .ingest_import_page(page.clone(), metadata.clone())
        .await
        .expect("first import page");
    assert_eq!(first.applied, 1);
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM import_page_reports
             WHERE workspace_id = $1 AND channel_id = $2 AND source_file_sha256 = $3",
        )
        .bind(f.workspace_a)
        .bind(f.channel_a)
        .bind(&metadata.source_file_sha256)
        .fetch_one(&db.owner)
        .await
        .unwrap(),
        1
    );

    let replay = db
        .store
        .ingest_import_page(page, metadata.clone())
        .await
        .expect("idempotent import replay");
    assert_eq!(replay.duplicate, 1);
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM import_page_reports
             WHERE workspace_id = $1 AND channel_id = $2 AND source_file_sha256 = $3",
        )
        .bind(f.workspace_a)
        .bind(f.channel_a)
        .bind(&metadata.source_file_sha256)
        .fetch_one(&db.owner)
        .await
        .unwrap(),
        1
    );
    assert_eq!(
        sqlx::query_scalar::<_, Option<String>>(
            "SELECT next_cursor FROM ingest_checkpoints
             WHERE workspace_id = $1 AND channel_id = $2 AND checkpoint_key = $3",
        )
        .bind(f.workspace_a)
        .bind(f.channel_a)
        .bind("offline:synthetic-audit")
        .fetch_one(&db.owner)
        .await
        .unwrap(),
        None
    );

    // A valid empty page is accepted and audited without a raw payload.
    let empty_metadata = ImportPageMetadata {
        source_file_sha256: "b".repeat(64),
        parser_revision: metadata.parser_revision.clone(),
        source_name: metadata.source_name.clone(),
        observed_at: metadata.observed_at.clone(),
        workspace_id: f.workspace_a,
        channel_id: f.channel_a,
        source_kind: SourceKind::Import,
        first_source_ts: None,
        last_source_ts: None,
        records_seen: 0,
        events_emitted: 0,
        records_held: 0,
        records_with_unresolved_attachments: 0,
        attachments_unresolved: 0,
        unresolved_attachments: Vec::new(),
        event_ids: Vec::new(),
        held_by_reason: BTreeMap::new(),
        held_records: Vec::new(),
        complete: true,
        partial: false,
    };
    db.store
        .ingest_import_page(
            IngestPage {
                workspace_id: f.workspace_a,
                channel_id: f.channel_a,
                checkpoint_key: "offline:synthetic-empty".to_owned(),
                next_cursor: None,
                events: Vec::new(),
            },
            empty_metadata,
        )
        .await
        .expect("valid empty import page");

    // Held coverage stores only ordinal/reason metadata and is marked partial.
    let mut held_by_reason = BTreeMap::new();
    held_by_reason.insert("invalid_record".to_owned(), 1);
    let held_metadata = ImportPageMetadata {
        source_file_sha256: "c".repeat(64),
        parser_revision: metadata.parser_revision.clone(),
        source_name: metadata.source_name.clone(),
        observed_at: metadata.observed_at.clone(),
        workspace_id: f.workspace_a,
        channel_id: f.channel_a,
        source_kind: SourceKind::Import,
        first_source_ts: None,
        last_source_ts: None,
        records_seen: 1,
        events_emitted: 0,
        records_held: 1,
        records_with_unresolved_attachments: 0,
        attachments_unresolved: 0,
        unresolved_attachments: Vec::new(),
        event_ids: Vec::new(),
        held_by_reason,
        held_records: vec![ImportHeldRecord {
            record_index: 0,
            event_id: None,
            reason: "invalid_record".to_owned(),
        }],
        complete: false,
        partial: true,
    };
    let held_page = IngestPage {
        workspace_id: f.workspace_a,
        channel_id: f.channel_a,
        checkpoint_key: "offline:synthetic-held".to_owned(),
        next_cursor: Some("resume-held".to_owned()),
        events: Vec::new(),
    };
    db.store
        .ingest_import_page(held_page.clone(), held_metadata.clone())
        .await
        .expect("held import page");
    db.store
        .ingest_import_page(held_page, held_metadata.clone())
        .await
        .expect("idempotent held import replay");
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM import_held_records r
             JOIN import_page_reports p ON p.id = r.report_id
             WHERE p.source_file_sha256 = $1",
        )
        .bind(&held_metadata.source_file_sha256)
        .fetch_one(&db.owner)
        .await
        .unwrap(),
        1
    );

    // A source identity failure occurs after the transaction starts.  The
    // checkpoint and report must both roll back together.
    let bad_metadata = ImportPageMetadata {
        source_file_sha256: "d".repeat(64),
        ..metadata
    };
    let bad_result = db
        .store
        .ingest_import_page(
            IngestPage {
                workspace_id: f.workspace_a,
                channel_id: f.channel_a,
                checkpoint_key: "offline:synthetic-rollback".to_owned(),
                next_cursor: Some("must-not-commit".to_owned()),
                events: vec![event(
                    f.workspace_a,
                    "offline:synthetic-page-event-1",
                    "T_SYN_A",
                    "C_NOT_ALLOWLISTED",
                    "1700000301.000001",
                    "1700000301.000001",
                    SourceKind::Import,
                    upsert("must roll back", "U_SYN_A", None, Vec::new()),
                )],
            },
            bad_metadata,
        )
        .await;
    assert_eq!(
        bad_result,
        Err(ArchiveError::InvalidInput("source_identity"))
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM import_page_reports
             WHERE workspace_id = $1 AND channel_id = $2 AND checkpoint_key = 'offline:synthetic-rollback'",
        )
        .bind(f.workspace_a)
        .bind(f.channel_a)
        .fetch_one(&db.owner)
        .await
        .unwrap(),
        0
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM ingest_checkpoints
             WHERE workspace_id = $1 AND channel_id = $2 AND checkpoint_key = 'offline:synthetic-rollback'",
        )
        .bind(f.workspace_a)
        .bind(f.channel_a)
        .fetch_one(&db.owner)
        .await
        .unwrap(),
        0
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM event_inbox
             WHERE workspace_id = $1 AND event_id = 'offline:synthetic-page-event-1'
               AND source_ts = '1700000301.000001'",
        )
        .bind(f.workspace_a)
        .fetch_one(&db.owner)
        .await
        .unwrap(),
        0
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM messages
             WHERE workspace_id = $1 AND channel_id = $2
               AND source_ts = '1700000301.000001'",
        )
        .bind(f.workspace_a)
        .bind(f.channel_a)
        .fetch_one(&db.owner)
        .await
        .unwrap(),
        0
    );
}

#[tokio::test]
#[ignore = "requires dedicated synthetic PostgreSQL"]
async fn postgres_jobs_are_fenced_and_embedding_versions_are_safe() {
    let db = setup().await;
    let f = &db.fixture;
    sqlx::query(
        "INSERT INTO embedding_models (name, revision, dimensions, state, is_fake)
         VALUES ($1, $2, 2, 'ready', false)
         ON CONFLICT (name, revision) DO UPDATE SET dimensions = 2, state = 'ready', is_fake = false",
    )
    .bind(MODEL_NAME)
    .bind(MODEL_REVISION)
    .execute(&db.owner)
    .await
    .expect("seed ready real-model registry row");

    let lease_job_id = db
        .store
        .enqueue_job(
            "synthetic-lease",
            "synthetic-lease-key",
            Some(f.workspace_a),
            Some(f.channel_a),
            None,
            json!({"purpose": "lease-fencing"}),
        )
        .await
        .unwrap();
    let lease = db
        .store
        .claim_job(
            "worker-a",
            &["synthetic-lease".to_owned()],
            Duration::seconds(2),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(lease.id, lease_job_id);
    assert!(
        !db.store
            .renew_job(lease.id, Uuid::new_v4(), Duration::seconds(2))
            .await
            .unwrap()
    );
    assert!(
        db.store
            .renew_job(lease.id, lease.lease_token, Duration::seconds(2))
            .await
            .unwrap()
    );
    sqlx::query(
        "UPDATE jobs SET lease_expires_at = clock_timestamp() - interval '1 second' WHERE id = $1",
    )
    .bind(lease.id)
    .execute(&db.owner)
    .await
    .unwrap();
    let reclaimed = db
        .store
        .claim_job(
            "worker-b",
            &["synthetic-lease".to_owned()],
            Duration::seconds(2),
        )
        .await
        .unwrap()
        .unwrap();
    assert_ne!(lease.lease_token, reclaimed.lease_token);
    assert!(
        !db.store
            .complete_job(lease.id, lease.lease_token)
            .await
            .unwrap()
    );
    assert!(
        db.store
            .complete_job(reclaimed.id, reclaimed.lease_token)
            .await
            .unwrap()
    );

    let message_one_event = event(
        f.workspace_a,
        "embed-one",
        "T_SYN_A",
        "C_SYN_A",
        "1700000100.000001",
        "1700000100.000001",
        SourceKind::Event,
        upsert("embedding version one", "U_SYN_A", None, Vec::new()),
    );
    db.store.apply_event(message_one_event).await.unwrap();
    let message_one = message_row(&db.owner, f.workspace_a, "1700000100.000001").await;
    let lease_one = claim_embedding_for(&db.store, message_one.id).await;
    let old_write = EmbeddingWrite {
        job_id: lease_one.id,
        lease_token: lease_one.lease_token,
        message_id: message_one.id,
        content_version: message_one.content_version.clone(),
        model_name: MODEL_NAME.to_owned(),
        model_revision: MODEL_REVISION.to_owned(),
        chunk_index: 0,
        source_hash: message_one.content_hash.clone(),
        vector: vec![1.0, 0.0],
    };
    db.store
        .apply_event(event(
            f.workspace_a,
            "embed-one-edit",
            "T_SYN_A",
            "C_SYN_A",
            "1700000100.000001",
            "1700000101.000001",
            SourceKind::Event,
            upsert("embedding version two", "U_SYN_A", None, Vec::new()),
        ))
        .await
        .unwrap();
    assert!(!db.store.complete_embedding(old_write).await.unwrap());
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT state FROM jobs WHERE id = $1")
            .bind(lease_one.id)
            .fetch_one(&db.owner)
            .await
            .unwrap(),
        "cancelled"
    );

    let message_two_event = event(
        f.workspace_a,
        "embed-two",
        "T_SYN_A",
        "C_SYN_A",
        "1700000102.000001",
        "1700000102.000001",
        SourceKind::Event,
        upsert("embedding delete", "U_SYN_A", None, Vec::new()),
    );
    db.store.apply_event(message_two_event).await.unwrap();
    let message_two = message_row(&db.owner, f.workspace_a, "1700000102.000001").await;
    let lease_two = claim_embedding_for(&db.store, message_two.id).await;
    db.store
        .apply_event(event(
            f.workspace_a,
            "embed-two-delete",
            "T_SYN_A",
            "C_SYN_A",
            "1700000102.000001",
            "1700000103.000001",
            SourceKind::Event,
            Change::Delete,
        ))
        .await
        .unwrap();
    assert!(
        !db.store
            .complete_embedding(EmbeddingWrite {
                job_id: lease_two.id,
                lease_token: lease_two.lease_token,
                message_id: message_two.id,
                content_version: message_two.content_version,
                model_name: MODEL_NAME.to_owned(),
                model_revision: MODEL_REVISION.to_owned(),
                chunk_index: 0,
                source_hash: message_two.content_hash,
                vector: vec![1.0, 0.0],
            })
            .await
            .unwrap()
    );
    assert_eq!(
        message_row(&db.owner, f.workspace_a, "1700000102.000001")
            .await
            .state,
        "deleted"
    );

    let message_three = event(
        f.workspace_a,
        "embed-three",
        "T_SYN_A",
        "C_SYN_A",
        "1700000104.000001",
        "1700000104.000001",
        SourceKind::Event,
        upsert("job identity one", "U_SYN_A", None, Vec::new()),
    );
    let message_four = event(
        f.workspace_a,
        "embed-four",
        "T_SYN_A",
        "C_SYN_A",
        "1700000105.000001",
        "1700000105.000001",
        SourceKind::Event,
        upsert("job identity two", "U_SYN_A", None, Vec::new()),
    );
    let message_five = event(
        f.workspace_a,
        "embed-five",
        "T_SYN_A",
        "C_SYN_A",
        "1700000106.000001",
        "1700000106.000001",
        SourceKind::Event,
        upsert("dimension checked success", "U_SYN_A", None, Vec::new()),
    );
    db.store.apply_event(message_three).await.unwrap();
    db.store.apply_event(message_four).await.unwrap();
    db.store.apply_event(message_five).await.unwrap();
    let three = message_row(&db.owner, f.workspace_a, "1700000104.000001").await;
    let four = message_row(&db.owner, f.workspace_a, "1700000105.000001").await;
    let five = message_row(&db.owner, f.workspace_a, "1700000106.000001").await;
    let lease_three = claim_embedding_for(&db.store, three.id).await;
    assert!(
        !db.store
            .complete_embedding(EmbeddingWrite {
                job_id: lease_three.id,
                lease_token: lease_three.lease_token,
                message_id: four.id,
                content_version: four.content_version.clone(),
                model_name: MODEL_NAME.to_owned(),
                model_revision: MODEL_REVISION.to_owned(),
                chunk_index: 0,
                source_hash: four.content_hash.clone(),
                vector: vec![1.0, 0.0],
            })
            .await
            .unwrap()
    );
    assert!(
        db.store
            .retry_job(
                lease_three.id,
                lease_three.lease_token,
                Utc::now(),
                "identity_mismatch"
            )
            .await
            .unwrap()
    );

    let lease_four = claim_embedding_for(&db.store, four.id).await;
    assert_eq!(
        db.store
            .complete_embedding(EmbeddingWrite {
                job_id: lease_four.id,
                lease_token: lease_four.lease_token,
                message_id: four.id,
                content_version: four.content_version,
                model_name: MODEL_NAME.to_owned(),
                model_revision: MODEL_REVISION.to_owned(),
                chunk_index: 0,
                source_hash: four.content_hash,
                vector: vec![0.1, 0.2, 0.3],
            })
            .await,
        Err(ArchiveError::InvalidInput("embedding_dimension_mismatch"))
    );
    assert!(
        db.store
            .retry_job(
                lease_four.id,
                lease_four.lease_token,
                Utc::now(),
                "dimension_mismatch"
            )
            .await
            .unwrap()
    );

    let lease_five = claim_embedding_for(&db.store, five.id).await;
    assert!(
        db.store
            .complete_embedding(EmbeddingWrite {
                job_id: lease_five.id,
                lease_token: lease_five.lease_token,
                message_id: five.id,
                content_version: five.content_version,
                model_name: MODEL_NAME.to_owned(),
                model_revision: MODEL_REVISION.to_owned(),
                chunk_index: 0,
                source_hash: five.content_hash,
                vector: vec![1.0, 0.0],
            })
            .await
            .unwrap()
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT state FROM embeddings WHERE message_id = $1")
            .bind(five.id)
            .fetch_one(&db.owner)
            .await
            .unwrap(),
        "ready"
    );
    assert_eq!(sqlx::query_scalar::<_, String>("SELECT state FROM jobs WHERE message_id = $1 AND job_type = 'embedding' ORDER BY created_at DESC LIMIT 1").bind(five.id).fetch_one(&db.owner).await.unwrap(), "succeeded");
}

#[tokio::test]
#[ignore = "requires dedicated synthetic PostgreSQL"]
async fn postgres_semantic_search_and_atomic_multichunk_commit() {
    let db = setup().await;
    let f = &db.fixture;
    sqlx::query(
        "INSERT INTO embedding_models (name, revision, dimensions, state, is_fake)
         VALUES ('synthetic-real', 'rev-1', 2, 'ready', false)
         ON CONFLICT (name, revision) DO UPDATE
         SET dimensions = 2, state = 'ready', is_fake = false",
    )
    .execute(&db.owner)
    .await
    .expect("seed synthetic non-fake model");
    let real_store = db
        .store
        .clone()
        .with_embedding_provider(Arc::new(MockRealProvider))
        .expect("attach mock real provider");
    assert!(
        real_store
            .status(&db.auth_a, f.workspace_a)
            .await
            .expect("semantic status")
            .semantic_ready
    );
    assert_eq!(
        db.store
            .search(
                &db.auth_a,
                f.workspace_a,
                SearchRequest {
                    query: "合成 semantic".to_owned(),
                    mode: SearchMode::Semantic,
                    channel_ids: Vec::new(),
                    sender_ids: Vec::new(),
                    from: None,
                    to: None,
                    limit: 10,
                    cursor: None,
                },
            )
            .await,
        Err(ArchiveError::SemanticUnavailable)
    );

    real_store
        .apply_event(event(
            f.workspace_a,
            "semantic-one",
            "T_SYN_A",
            "C_SYN_A",
            "1700000200.000001",
            "1700000200.000001",
            SourceKind::Event,
            upsert("意味検索の第一本文", "U_SYN_A", None, Vec::new()),
        ))
        .await
        .unwrap();
    let first = message_row(&db.owner, f.workspace_a, "1700000200.000001").await;
    sqlx::query("DELETE FROM jobs WHERE message_id = $1 AND job_type = 'embedding'")
        .bind(first.id)
        .execute(&db.owner)
        .await
        .unwrap();
    let first_job = real_store
        .enqueue_embedding_reindex(first.id, "synthetic-real", "rev-1")
        .await
        .unwrap();
    let first_lease = claim_embedding_for_model(&real_store, first.id, "synthetic-real").await;
    assert_eq!(first_lease.id, first_job);
    assert!(
        real_store
            .complete_embeddings(EmbeddingBatchWrite {
                job_id: first_lease.id,
                lease_token: first_lease.lease_token,
                message_id: first.id,
                content_version: first.content_version.clone(),
                model_name: "synthetic-real".to_owned(),
                model_revision: "rev-1".to_owned(),
                source_hash: first.content_hash.clone(),
                chunks: vec![
                    EmbeddingChunkWrite {
                        chunk_index: 0,
                        vector: vec![1.0, 0.0],
                    },
                    EmbeddingChunkWrite {
                        chunk_index: 1,
                        vector: vec![0.0, 1.0],
                    },
                ],
            })
            .await
            .unwrap()
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM embeddings
             WHERE message_id = $1 AND model_name = 'synthetic-real' AND state = 'ready'",
        )
        .bind(first.id)
        .fetch_one(&db.owner)
        .await
        .unwrap(),
        2
    );

    // A bad later chunk fails before any delete/insert, so no partial batch
    // becomes visible and the lease can be retried by the worker.
    real_store
        .apply_event(event(
            f.workspace_a,
            "semantic-invalid-batch",
            "T_SYN_A",
            "C_SYN_A",
            "1700000201.000001",
            "1700000201.000001",
            SourceKind::Event,
            upsert("無効なmultichunk本文", "U_SYN_A", None, Vec::new()),
        ))
        .await
        .unwrap();
    let invalid = message_row(&db.owner, f.workspace_a, "1700000201.000001").await;
    sqlx::query("DELETE FROM jobs WHERE message_id = $1 AND job_type = 'embedding'")
        .bind(invalid.id)
        .execute(&db.owner)
        .await
        .unwrap();
    real_store
        .enqueue_embedding_reindex(invalid.id, "synthetic-real", "rev-1")
        .await
        .unwrap();
    let invalid_lease = claim_embedding_for_model(&real_store, invalid.id, "synthetic-real").await;
    assert_eq!(
        real_store
            .complete_embeddings(EmbeddingBatchWrite {
                job_id: invalid_lease.id,
                lease_token: invalid_lease.lease_token,
                message_id: invalid.id,
                content_version: invalid.content_version.clone(),
                model_name: "synthetic-real".to_owned(),
                model_revision: "rev-1".to_owned(),
                source_hash: invalid.content_hash.clone(),
                chunks: vec![
                    EmbeddingChunkWrite {
                        chunk_index: 0,
                        vector: vec![1.0, 0.0],
                    },
                    EmbeddingChunkWrite {
                        chunk_index: 1,
                        vector: vec![1.0, 2.0, 3.0],
                    },
                ],
            })
            .await,
        Err(ArchiveError::InvalidInput("embedding_dimension_mismatch"))
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM embeddings WHERE message_id = $1")
            .bind(invalid.id)
            .fetch_one(&db.owner)
            .await
            .unwrap(),
        0
    );
    assert!(
        real_store
            .retry_job(
                invalid_lease.id,
                invalid_lease.lease_token,
                Utc::now(),
                "dimension_mismatch",
            )
            .await
            .unwrap()
    );

    real_store
        .apply_event(event(
            f.workspace_a,
            "semantic-two",
            "T_SYN_A",
            "C_SYN_A",
            "1700000202.000001",
            "1700000202.000001",
            SourceKind::Event,
            upsert("意味検索の第二本文", "U_SYN_A", None, Vec::new()),
        ))
        .await
        .unwrap();
    let second = message_row(&db.owner, f.workspace_a, "1700000202.000001").await;
    sqlx::query("DELETE FROM jobs WHERE message_id = $1 AND job_type = 'embedding'")
        .bind(second.id)
        .execute(&db.owner)
        .await
        .unwrap();
    real_store
        .enqueue_embedding_reindex(second.id, "synthetic-real", "rev-1")
        .await
        .unwrap();
    let second_lease = claim_embedding_for_model(&real_store, second.id, "synthetic-real").await;
    assert!(
        real_store
            .complete_embeddings(EmbeddingBatchWrite {
                job_id: second_lease.id,
                lease_token: second_lease.lease_token,
                message_id: second.id,
                content_version: second.content_version,
                model_name: "synthetic-real".to_owned(),
                model_revision: "rev-1".to_owned(),
                source_hash: second.content_hash,
                chunks: vec![EmbeddingChunkWrite {
                    chunk_index: 0,
                    vector: vec![0.0, 1.0],
                }],
            })
            .await
            .unwrap()
    );

    // Reindexing a changed body with fewer chunks removes the old ready tail
    // atomically before exposing the new current version.
    real_store
        .apply_event(event(
            f.workspace_a,
            "semantic-one-edit",
            "T_SYN_A",
            "C_SYN_A",
            "1700000200.000001",
            "1700000203.000001",
            SourceKind::Event,
            upsert("意味検索の編集後本文", "U_SYN_A", None, Vec::new()),
        ))
        .await
        .unwrap();
    let first_edit = message_row(&db.owner, f.workspace_a, "1700000200.000001").await;
    sqlx::query("DELETE FROM jobs WHERE message_id = $1 AND job_type = 'embedding'")
        .bind(first_edit.id)
        .execute(&db.owner)
        .await
        .unwrap();
    real_store
        .enqueue_embedding_reindex(first_edit.id, "synthetic-real", "rev-1")
        .await
        .unwrap();
    let edit_lease = claim_embedding_for_model(&real_store, first_edit.id, "synthetic-real").await;
    assert!(
        real_store
            .complete_embeddings(EmbeddingBatchWrite {
                job_id: edit_lease.id,
                lease_token: edit_lease.lease_token,
                message_id: first_edit.id,
                content_version: first_edit.content_version,
                model_name: "synthetic-real".to_owned(),
                model_revision: "rev-1".to_owned(),
                source_hash: first_edit.content_hash,
                chunks: vec![EmbeddingChunkWrite {
                    chunk_index: 0,
                    vector: vec![1.0, 0.0],
                }],
            })
            .await
            .unwrap()
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM embeddings
             WHERE message_id = $1 AND model_name = 'synthetic-real' AND state = 'ready'",
        )
        .bind(first_edit.id)
        .fetch_one(&db.owner)
        .await
        .unwrap(),
        1
    );

    let first_page = real_store
        .search(
            &db.auth_a,
            f.workspace_a,
            SearchRequest {
                query: "言い換え検索語".to_owned(),
                mode: SearchMode::Semantic,
                channel_ids: vec![f.channel_a],
                sender_ids: Vec::new(),
                from: None,
                to: None,
                limit: 1,
                cursor: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(first_page.items.len(), 1);
    assert_eq!(first_page.items[0].message.id, first_edit.id);
    assert_eq!(first_page.items[0].score, Some(1.0));
    let next = first_page.next_cursor.expect("semantic cursor");
    let second_page = real_store
        .search(
            &db.auth_a,
            f.workspace_a,
            SearchRequest {
                query: "言い換え検索語".to_owned(),
                mode: SearchMode::Semantic,
                channel_ids: vec![f.channel_a],
                sender_ids: Vec::new(),
                from: None,
                to: None,
                limit: 1,
                cursor: Some(next),
            },
        )
        .await
        .unwrap();
    assert_eq!(second_page.items.len(), 1);
    assert_eq!(second_page.items[0].message.id, second.id);
    assert_eq!(second_page.items[0].score, Some(0.0));
}

#[tokio::test]
#[ignore = "requires dedicated synthetic PostgreSQL"]
async fn postgres_purge_erases_deleted_derivatives_and_fences_late_imports() {
    let db = setup().await;
    let f = &db.fixture;
    let file = FileInput {
        slack_file_id: "F_SYN_PURGE".to_owned(),
        name: "synthetic.txt".to_owned(),
        mime_type: Some("text/plain".to_owned()),
        size: Some(17),
    };
    let initial = event(
        f.workspace_a,
        "purge-initial",
        "T_SYN_A",
        "C_SYN_A",
        "1700000300.000001",
        "1700000300.000001",
        SourceKind::Event,
        upsert("削除前の合成本文", "U_SYN_A", None, vec![file.clone()]),
    );
    assert_eq!(
        db.store.apply_event(initial.clone()).await.unwrap(),
        ApplyOutcome::Applied
    );
    let old = message_row(&db.owner, f.workspace_a, "1700000300.000001").await;
    let old_embedding_lease = claim_embedding_for(&db.store, old.id).await;

    let edit = event(
        f.workspace_a,
        "purge-edit",
        "T_SYN_A",
        "C_SYN_A",
        "1700000300.000001",
        "1700000301.000001",
        SourceKind::Event,
        upsert("編集後の合成本文", "U_SYN_A", None, vec![file.clone()]),
    );
    assert_eq!(
        db.store.apply_event(edit).await.unwrap(),
        ApplyOutcome::Applied
    );
    let current = message_row(&db.owner, f.workspace_a, "1700000300.000001").await;
    assert_ne!(old.content_hash, current.content_hash);
    let file_id: Uuid = sqlx::query_scalar(
        "SELECT f.id FROM files f JOIN message_files mf ON mf.file_id = f.id
         WHERE mf.message_id = $1",
    )
    .bind(current.id)
    .fetch_one(&db.owner)
    .await
    .expect("current synthetic file");
    sqlx::query(
        "INSERT INTO embeddings
            (id, message_id, chunk_index, model_name, model_revision, dimensions,
             source_hash, content_version, vector, state)
         VALUES ($1, $2, 0, 'synthetic-purge-model', 'rev-1', 2, $3, $4,
                 CAST('[1,0]' AS vector), 'ready')",
    )
    .bind(Uuid::new_v4())
    .bind(current.id)
    .bind(&current.content_hash)
    .bind(&current.content_version)
    .execute(&db.owner)
    .await
    .expect("seed current synthetic embedding");

    let delete = event(
        f.workspace_a,
        "purge-delete",
        "T_SYN_A",
        "C_SYN_A",
        "1700000300.000001",
        "1700000302.000001",
        SourceKind::Event,
        Change::Delete,
    );
    assert_eq!(
        db.store.apply_event(delete).await.unwrap(),
        ApplyOutcome::Applied
    );
    let purge_lease = db
        .store
        .claim_job(
            "synthetic-purge-worker",
            &["purge_message".to_owned()],
            Duration::seconds(30),
        )
        .await
        .unwrap()
        .expect("purge job");
    assert_eq!(purge_lease.message_id, Some(current.id));
    let result = db
        .store
        .purge_message(purge_lease.id, purge_lease.lease_token)
        .await
        .unwrap()
        .expect("live purge lease");
    assert_eq!(result.status, PurgeStatus::Completed);
    assert!(result.revisions_removed >= 1);
    assert_eq!(result.embeddings_removed, 1);
    assert_eq!(result.file_links_removed, 1);
    assert_eq!(result.files_removed, 1);
    assert!(result.event_payloads_purged >= 3);

    let message = sqlx::query(
        "SELECT state, body_text, content_hash, author_slack_user_id, source_team_id
         FROM messages WHERE id = $1",
    )
    .bind(current.id)
    .fetch_one(&db.owner)
    .await
    .unwrap();
    assert_eq!(message.try_get::<String, _>("state").unwrap(), "deleted");
    assert!(
        message
            .try_get::<Option<String>, _>("body_text")
            .unwrap()
            .is_none()
    );
    assert_eq!(
        message.try_get::<Vec<u8>, _>("content_hash").unwrap(),
        vec![0_u8; 32]
    );
    assert_eq!(
        message
            .try_get::<String, _>("author_slack_user_id")
            .unwrap(),
        "[purged]"
    );
    assert_eq!(
        message.try_get::<String, _>("source_team_id").unwrap(),
        "[purged]"
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM message_revisions WHERE message_id = $1"
        )
        .bind(current.id)
        .fetch_one(&db.owner)
        .await
        .unwrap(),
        0
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM embeddings WHERE message_id = $1")
            .bind(current.id)
            .fetch_one(&db.owner)
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM message_files WHERE message_id = $1")
            .bind(current.id)
            .fetch_one(&db.owner)
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM files WHERE id = $1")
            .bind(file_id)
            .fetch_one(&db.owner)
            .await
            .unwrap(),
        0
    );
    let tombstone = sqlx::query(
        "SELECT purge_state, purged_at, purge_policy FROM deletion_tombstones
         WHERE workspace_id = $1 AND channel_id = $2 AND source_ts = '1700000300.000001'",
    )
    .bind(f.workspace_a)
    .bind(f.channel_a)
    .fetch_one(&db.owner)
    .await
    .unwrap();
    assert_eq!(
        tombstone.try_get::<String, _>("purge_state").unwrap(),
        "completed"
    );
    assert!(
        tombstone
            .try_get::<Option<DateTime<Utc>>, _>("purged_at")
            .unwrap()
            .is_some()
    );
    assert_eq!(
        tombstone.try_get::<String, _>("purge_policy").unwrap(),
        "d0_immediate_synthetic"
    );
    let inbox = sqlx::query(
        "SELECT count(*) AS count, count(*) FILTER (WHERE payload = '{\"purged\":true}'::jsonb) AS purged,
                count(*) FILTER (WHERE payload_purged_at IS NOT NULL) AS marked
         FROM event_inbox WHERE workspace_id = $1 AND source_channel_id = 'C_SYN_A'
           AND source_ts = '1700000300.000001'",
    )
    .bind(f.workspace_a)
    .fetch_one(&db.owner)
    .await
    .unwrap();
    assert_eq!(inbox.try_get::<i64, _>("count").unwrap(), 3);
    assert_eq!(inbox.try_get::<i64, _>("purged").unwrap(), 3);
    assert_eq!(inbox.try_get::<i64, _>("marked").unwrap(), 3);

    // A worker that started before delete cannot commit an old vector after
    // purge.  The purge transaction cancelled its lease/job and removed all
    // current rows.
    assert!(
        !db.store
            .complete_embedding(EmbeddingWrite {
                job_id: old_embedding_lease.id,
                lease_token: old_embedding_lease.lease_token,
                message_id: old.id,
                content_version: old.content_version,
                model_name: "synthetic-purge-model".to_owned(),
                model_revision: "rev-1".to_owned(),
                chunk_index: 0,
                source_hash: old.content_hash,
                vector: vec![1.0, 0.0],
            })
            .await
            .unwrap()
    );

    // The old import and a new event id both remain tombstoned, while their
    // inbox payloads are fixed markers rather than retained raw bodies.
    let late = event(
        f.workspace_a,
        "purge-late-import",
        "T_SYN_A",
        "C_SYN_A",
        "1700000300.000001",
        "1700000301.000001",
        SourceKind::Import,
        upsert("旧importで復活してはいけない", "U_SYN_A", None, Vec::new()),
    );
    assert_eq!(
        db.store.apply_event(late).await.unwrap(),
        ApplyOutcome::Tombstoned
    );
    assert_eq!(
        db.store.apply_event(initial).await.unwrap(),
        ApplyOutcome::Tombstoned
    );
    let late_payload: Value = sqlx::query_scalar(
        "SELECT payload FROM event_inbox WHERE workspace_id = $1 AND event_id = 'purge-late-import'",
    )
    .bind(f.workspace_a)
    .fetch_one(&db.owner)
    .await
    .unwrap();
    assert_eq!(late_payload, json!({"purged": true}));
}

#[tokio::test]
#[ignore = "requires dedicated synthetic PostgreSQL"]
async fn postgres_purge_blocks_external_object_and_reconcile_stays_local() {
    let db = setup().await;
    let f = &db.fixture;
    let file = FileInput {
        slack_file_id: "F_SYN_PURGE_EXTERNAL".to_owned(),
        name: "synthetic-object.bin".to_owned(),
        mime_type: Some("application/octet-stream".to_owned()),
        size: Some(4),
    };
    db.store
        .apply_event(event(
            f.workspace_a,
            "purge-external-upsert",
            "T_SYN_A",
            "C_SYN_A",
            "1700000310.000001",
            "1700000310.000001",
            SourceKind::Event,
            upsert("外部object保持テスト", "U_SYN_A", None, vec![file]),
        ))
        .await
        .unwrap();
    let message = message_row(&db.owner, f.workspace_a, "1700000310.000001").await;
    let file_id: Uuid =
        sqlx::query_scalar("SELECT file_id FROM message_files WHERE message_id = $1")
            .bind(message.id)
            .fetch_one(&db.owner)
            .await
            .unwrap();
    let object_ref = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaf";
    sqlx::query("UPDATE files SET object_ref = $2, state = 'ready' WHERE id = $1")
        .bind(file_id)
        .bind(object_ref)
        .execute(&db.owner)
        .await
        .unwrap();
    db.store
        .apply_event(event(
            f.workspace_a,
            "purge-external-delete",
            "T_SYN_A",
            "C_SYN_A",
            "1700000310.000001",
            "1700000311.000001",
            SourceKind::Event,
            Change::Delete,
        ))
        .await
        .unwrap();
    let lease = db
        .store
        .claim_job(
            "synthetic-purge-worker",
            &["purge_message".to_owned()],
            Duration::seconds(30),
        )
        .await
        .unwrap()
        .unwrap();
    let result = db
        .store
        .purge_message(lease.id, lease.lease_token)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.status, PurgeStatus::RetryPendingExternalObject);
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT state FROM jobs WHERE id = $1",)
            .bind(lease.id)
            .fetch_one(&db.owner)
            .await
            .unwrap(),
        "retry_wait"
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>(
            "SELECT purge_state FROM deletion_tombstones WHERE workspace_id = $1
             AND channel_id = $2 AND source_ts = '1700000310.000001'",
        )
        .bind(f.workspace_a)
        .bind(f.channel_a)
        .fetch_one(&db.owner)
        .await
        .unwrap(),
        "blocked"
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM message_files WHERE message_id = $1")
            .bind(message.id)
            .fetch_one(&db.owner)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        sqlx::query_scalar::<_, Option<String>>("SELECT object_ref FROM files WHERE id = $1")
            .bind(file_id)
            .fetch_one(&db.owner)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>(
            "SELECT object_ref FROM file_object_retirements
             WHERE file_id = $1 AND state = 'pending'",
        )
        .bind(file_id)
        .fetch_one(&db.owner)
        .await
        .unwrap(),
        object_ref
    );
    assert!(
        !db.store
            .acknowledge_file_object_purged(file_id, "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbf",)
            .await
            .unwrap()
    );
    // Hold the retry-wait purge row while an acknowledgement starts.  The
    // acknowledgement must wait on that job before it can touch the file;
    // a legacy file-first implementation would hold the file and fail the
    // NOWAIT probe below, reproducing the former lock inversion.
    let mut holder = db.owner.begin().await.unwrap();
    let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await
        .unwrap();
    sqlx::query("SELECT id FROM jobs WHERE id = $1 FOR UPDATE")
        .bind(lease.id)
        .fetch_one(&mut *holder)
        .await
        .unwrap();
    let ack_store = db.store.clone();
    let ack_object_ref = object_ref.to_owned();
    let ack_task = tokio::spawn(async move {
        ack_store
            .acknowledge_file_object_purged(file_id, &ack_object_ref)
            .await
    });
    let mut inspector = db.owner.acquire().await.unwrap();
    let waiter_seen = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (
                     SELECT 1
                     FROM pg_locks waiter
                     JOIN pg_locks holder
                       ON holder.locktype = 'transactionid'
                      AND holder.transactionid = waiter.transactionid
                     WHERE waiter.granted = false
                       AND waiter.locktype = 'transactionid'
                       AND holder.pid = $1 AND holder.granted
                 )",
            )
            .bind(holder_pid)
            .fetch_one(&mut *inspector)
            .await
            .unwrap();
            if waiting {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(
        waiter_seen.is_ok(),
        "ack did not wait on the held purge job"
    );
    let mut probe = db.owner.acquire().await.unwrap();
    let file_probe = sqlx::query("SELECT id FROM files WHERE id = $1 FOR UPDATE NOWAIT")
        .bind(file_id)
        .fetch_one(&mut *probe)
        .await;
    assert!(
        file_probe.is_ok(),
        "ack held the file before waiting for the purge job"
    );
    holder.rollback().await.unwrap();
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(2), ack_task)
            .await
            .unwrap()
            .unwrap()
            .unwrap()
    );
    let retry_lease = db
        .store
        .claim_job(
            "synthetic-purge-worker",
            &["purge_message".to_owned()],
            Duration::seconds(30),
        )
        .await
        .unwrap()
        .expect("requeued purge after object acknowledgement");
    let retry_result = db
        .store
        .purge_message(retry_lease.id, retry_lease.lease_token)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(retry_result.status, PurgeStatus::Completed);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM files WHERE id = $1")
            .bind(file_id)
            .fetch_one(&db.owner)
            .await
            .unwrap(),
        0
    );

    // Reconcile status/blocking is a local DB operation.  It must not claim
    // that a Slack reconcile completed without an approved source.
    let reconcile_id = db
        .store
        .enqueue_job(
            "reconcile_message",
            &format!("synthetic-reconcile:{}", message.id),
            Some(f.workspace_a),
            Some(f.channel_a),
            Some(message.id),
            json!({"message_id": message.id, "source_version": "1700000311.000001"}),
        )
        .await
        .unwrap();
    let reconcile = db
        .store
        .claim_job(
            "synthetic-reconcile-worker",
            &["reconcile_message".to_owned()],
            Duration::seconds(30),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reconcile.id, reconcile_id);
    assert!(
        db.store
            .block_reconcile_job(
                reconcile.id,
                reconcile.lease_token,
                "slack_reconcile_requires_source"
            )
            .await
            .unwrap()
    );
    let status = db
        .store
        .reconcile_status(reconcile.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status.state, "blocked");
    assert_eq!(
        status.error_code.as_deref(),
        Some("slack_reconcile_requires_source")
    );
}

#[tokio::test]
#[ignore = "requires dedicated synthetic PostgreSQL"]
async fn postgres_file_delivery_record_and_late_download_are_fenced() {
    let db = setup().await;
    let f = &db.fixture;
    let checksum = [0x5a_u8; 32];
    let object_ref = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaf";
    let file = FileInput {
        slack_file_id: "F_SYN_DELIVERY_READY".to_owned(),
        name: "delivery-ready.txt".to_owned(),
        mime_type: Some("text/plain".to_owned()),
        size: Some(5),
    };
    db.store
        .apply_event(event(
            f.workspace_a,
            "delivery-ready-upsert",
            "T_SYN_A",
            "C_SYN_A",
            "1700000320.000001",
            "1700000320.000001",
            SourceKind::Event,
            upsert("暗号添付の合成本文", "U_SYN_A", None, vec![file]),
        ))
        .await
        .unwrap();
    let ready_message = message_row(&db.owner, f.workspace_a, "1700000320.000001").await;
    let ready_file_id: Uuid =
        sqlx::query_scalar("SELECT file_id FROM message_files WHERE message_id = $1")
            .bind(ready_message.id)
            .fetch_one(&db.owner)
            .await
            .unwrap();
    let ready_lease = db
        .store
        .claim_job(
            "synthetic-file-worker",
            &["file_download".to_owned()],
            Duration::seconds(30),
        )
        .await
        .unwrap()
        .expect("ready file lease");
    assert!(
        publish(&db, &ready_lease, ready_file_id, object_ref, checksum)
            .await
            .unwrap()
    );
    let record = db
        .store
        .file_delivery_record(&db.auth_a, f.workspace_a, ready_file_id)
        .await
        .unwrap();
    assert_eq!(record.metadata.state, "ready");
    assert_eq!(record.metadata.size, Some(5));
    assert_eq!(record.object_ref, object_ref);
    assert_eq!(record.checksum, checksum);
    assert_eq!(record.crypto_format, "age-v1");
    assert_eq!(record.key_version, "d0-age-x25519-v1");
    assert_eq!(
        db.store
            .file_delivery_record(&db.auth_b, f.workspace_a, ready_file_id)
            .await,
        Err(ArchiveError::NotFound)
    );
    // An edit can detach a ready object without creating a purge job.  The
    // retirement acknowledgement must clean the orphaned file row after the
    // external object has been removed.
    db.store
        .apply_event(event(
            f.workspace_a,
            "delivery-ready-edit",
            "T_SYN_A",
            "C_SYN_A",
            "1700000320.000001",
            "1700000320.000002",
            SourceKind::Event,
            upsert("添付を外した合成編集", "U_SYN_A", None, Vec::new()),
        ))
        .await
        .unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM file_object_retirements
             WHERE file_id = $1 AND object_ref = $2 AND state = 'pending'",
        )
        .bind(ready_file_id)
        .bind(object_ref)
        .fetch_one(&db.owner)
        .await
        .unwrap(),
        1
    );
    assert!(
        db.store
            .acknowledge_file_object_purged(ready_file_id, object_ref)
            .await
            .unwrap()
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM files WHERE id = $1")
            .bind(ready_file_id)
            .fetch_one(&db.owner)
            .await
            .unwrap(),
        0
    );
    // The file row may be gone after acknowledgement, but the workspace
    // registry remains the authoritative historical UUID fence.
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM file_object_uuid_registry
             WHERE workspace_id = $1 AND object_ref = $2",
        )
        .bind(f.workspace_a)
        .bind(object_ref)
        .fetch_one(&db.owner)
        .await
        .unwrap(),
        1
    );
    assert_eq!(
        sqlx::query_scalar::<_, Uuid>(
            "SELECT owner_file_id FROM file_object_uuid_allocations
             WHERE workspace_id = $1 AND object_ref = $2",
        )
        .bind(f.workspace_a)
        .bind(object_ref)
        .fetch_one(&db.owner)
        .await
        .unwrap(),
        ready_file_id
    );

    let reuse_file = FileInput {
        slack_file_id: "F_SYN_RETIRED_REUSE".to_owned(),
        name: "retired-reuse.txt".to_owned(),
        mime_type: Some("text/plain".to_owned()),
        size: Some(5),
    };
    db.store
        .apply_event(event(
            f.workspace_a,
            "retired-reuse-upsert",
            "T_SYN_A",
            "C_SYN_A",
            "1700000320.000003",
            "1700000320.000003",
            SourceKind::Event,
            upsert("退役UUID再利用拒否", "U_SYN_A", None, vec![reuse_file]),
        ))
        .await
        .unwrap();
    let reuse_message = message_row(&db.owner, f.workspace_a, "1700000320.000003").await;
    let reuse_file_id: Uuid =
        sqlx::query_scalar("SELECT file_id FROM message_files WHERE message_id = $1")
            .bind(reuse_message.id)
            .fetch_one(&db.owner)
            .await
            .unwrap();
    let reuse_lease = db
        .store
        .claim_job(
            "synthetic-file-worker",
            &["file_download".to_owned()],
            Duration::seconds(30),
        )
        .await
        .unwrap()
        .expect("retired UUID reuse lease");
    assert!(
        !publish(&db, &reuse_lease, reuse_file_id, object_ref, checksum)
            .await
            .unwrap()
    );
    assert_eq!(
        job_outcome(&db.owner, reuse_lease.id).await,
        (
            "cancelled".to_owned(),
            Some("file_object_retired".to_owned())
        )
    );
    let reuse_requeued_id = db
        .store
        .enqueue_job(
            "file_download",
            &format!("file:{reuse_file_id}"),
            Some(f.workspace_a),
            Some(f.channel_a),
            Some(reuse_message.id),
            json!({"file_id": reuse_file_id}),
        )
        .await
        .unwrap();
    assert_eq!(reuse_requeued_id, reuse_lease.id);
    let reuse_replacement_lease = db
        .store
        .claim_job(
            "synthetic-file-worker",
            &["file_download".to_owned()],
            Duration::seconds(30),
        )
        .await
        .unwrap()
        .expect("fresh UUID lease after retired UUID rejection");
    let replacement_object = "eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeef";
    assert!(
        publish(
            &db,
            &reuse_replacement_lease,
            reuse_file_id,
            replacement_object,
            checksum
        )
        .await
        .unwrap()
    );

    let late_file = FileInput {
        slack_file_id: "F_SYN_DELIVERY_LATE".to_owned(),
        name: "delivery-late.txt".to_owned(),
        mime_type: Some("text/plain".to_owned()),
        size: Some(4),
    };
    db.store
        .apply_event(event(
            f.workspace_a,
            "delivery-late-upsert",
            "T_SYN_A",
            "C_SYN_A",
            "1700000321.000001",
            "1700000321.000001",
            SourceKind::Event,
            upsert(
                "削除競合を確認する合成本文",
                "U_SYN_A",
                None,
                vec![late_file],
            ),
        ))
        .await
        .unwrap();
    let late_message = message_row(&db.owner, f.workspace_a, "1700000321.000001").await;
    let late_file_id: Uuid =
        sqlx::query_scalar("SELECT file_id FROM message_files WHERE message_id = $1")
            .bind(late_message.id)
            .fetch_one(&db.owner)
            .await
            .unwrap();
    let late_lease = db
        .store
        .claim_job(
            "synthetic-file-worker",
            &["file_download".to_owned()],
            Duration::seconds(30),
        )
        .await
        .unwrap()
        .expect("late file lease");
    db.store
        .apply_event(event(
            f.workspace_a,
            "delivery-late-delete",
            "T_SYN_A",
            "C_SYN_A",
            "1700000321.000001",
            "1700000322.000001",
            SourceKind::Event,
            Change::Delete,
        ))
        .await
        .unwrap();
    assert!(
        !publish(
            &db,
            &late_lease,
            late_file_id,
            "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbf",
            checksum
        )
        .await
        .unwrap()
    );
    let purge_lease = db
        .store
        .claim_job(
            "synthetic-purge-worker",
            &["purge_message".to_owned()],
            Duration::seconds(30),
        )
        .await
        .unwrap()
        .expect("late message purge lease");
    assert_eq!(
        db.store
            .purge_message(purge_lease.id, purge_lease.lease_token)
            .await
            .unwrap()
            .unwrap()
            .status,
        PurgeStatus::Completed
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM files WHERE id = $1")
            .bind(late_file_id)
            .fetch_one(&db.owner)
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
#[ignore = "requires dedicated synthetic PostgreSQL"]
async fn postgres_file_remove_readd_fences_old_object_and_requeues_job() {
    let db = setup().await;
    let f = &db.fixture;
    let file = FileInput {
        slack_file_id: "F_SYN_REATTACH".to_owned(),
        name: "reattach.bin".to_owned(),
        mime_type: Some("application/octet-stream".to_owned()),
        size: Some(4),
    };
    let old_object = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaf";
    let new_object = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbf";
    let checksum = [0x31_u8; 32];
    db.store
        .apply_event(event(
            f.workspace_a,
            "reattach-upsert",
            "T_SYN_A",
            "C_SYN_A",
            "1700000400.000001",
            "1700000400.000001",
            SourceKind::Event,
            upsert("再付着前の合成添付", "U_SYN_A", None, vec![file.clone()]),
        ))
        .await
        .unwrap();
    let message = message_row(&db.owner, f.workspace_a, "1700000400.000001").await;
    let file_id: Uuid =
        sqlx::query_scalar("SELECT file_id FROM message_files WHERE message_id = $1")
            .bind(message.id)
            .fetch_one(&db.owner)
            .await
            .unwrap();
    let first_lease = db
        .store
        .claim_job(
            "synthetic-file-worker",
            &["file_download".to_owned()],
            Duration::seconds(30),
        )
        .await
        .unwrap()
        .expect("initial file job");
    assert!(
        publish(&db, &first_lease, file_id, old_object, checksum)
            .await
            .unwrap()
    );

    db.store
        .apply_event(event(
            f.workspace_a,
            "reattach-remove",
            "T_SYN_A",
            "C_SYN_A",
            "1700000400.000001",
            "1700000401.000001",
            SourceKind::Event,
            upsert("添付をいったん外す合成編集", "U_SYN_A", None, Vec::new()),
        ))
        .await
        .unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, Option<String>>("SELECT object_ref FROM files WHERE id = $1")
            .bind(file_id)
            .fetch_one(&db.owner)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT state FROM files WHERE id = $1")
            .bind(file_id)
            .fetch_one(&db.owner)
            .await
            .unwrap(),
        "purged"
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM file_object_retirements
             WHERE file_id = $1 AND object_ref = $2 AND state = 'pending'",
        )
        .bind(file_id)
        .bind(old_object)
        .fetch_one(&db.owner)
        .await
        .unwrap(),
        1
    );

    db.store
        .apply_event(event(
            f.workspace_a,
            "reattach-upsert-again",
            "T_SYN_A",
            "C_SYN_A",
            "1700000400.000001",
            "1700000402.000001",
            SourceKind::Event,
            upsert(
                "同じSlack file IDを再付着する合成編集",
                "U_SYN_A",
                None,
                vec![file],
            ),
        ))
        .await
        .unwrap();
    let current = message_row(&db.owner, f.workspace_a, "1700000400.000001").await;
    let current_file_id: Uuid =
        sqlx::query_scalar("SELECT file_id FROM message_files WHERE message_id = $1")
            .bind(current.id)
            .fetch_one(&db.owner)
            .await
            .unwrap();
    assert_eq!(current_file_id, file_id);
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT state FROM files WHERE id = $1")
            .bind(file_id)
            .fetch_one(&db.owner)
            .await
            .unwrap(),
        "pending"
    );
    let requeued = sqlx::query(
        "SELECT state, message_id, payload->>'file_id' AS payload_file_id
         FROM jobs WHERE unique_key = $1",
    )
    .bind(format!("file:{file_id}"))
    .fetch_one(&db.owner)
    .await
    .unwrap();
    assert_eq!(requeued.try_get::<String, _>("state").unwrap(), "queued");
    assert_eq!(
        requeued.try_get::<Uuid, _>("message_id").unwrap(),
        current.id
    );
    assert_eq!(
        requeued.try_get::<String, _>("payload_file_id").unwrap(),
        file_id.to_string()
    );
    let second_lease = db
        .store
        .claim_job(
            "synthetic-file-worker",
            &["file_download".to_owned()],
            Duration::seconds(30),
        )
        .await
        .unwrap()
        .expect("requeued file job");
    assert_eq!(second_lease.message_id, Some(current.id));
    // Model the TOCTOU that motivated the durable UUID registry: the
    // external purge worker acknowledges the old object after reattachment,
    // while the original download lease is still in flight.  Removing the
    // short-lived retirement row must not make the old UUID publishable.
    assert!(
        db.store
            .acknowledge_file_object_purged(file_id, old_object)
            .await
            .unwrap()
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM file_object_retirements
             WHERE file_id = $1 AND object_ref = $2 AND state = 'pending'",
        )
        .bind(file_id)
        .bind(old_object)
        .fetch_one(&db.owner)
        .await
        .unwrap(),
        0
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM file_object_uuid_registry
             WHERE workspace_id = $1 AND object_ref = $2",
        )
        .bind(f.workspace_a)
        .bind(old_object)
        .fetch_one(&db.owner)
        .await
        .unwrap(),
        1
    );
    assert!(
        !publish(&db, &second_lease, file_id, old_object, checksum)
            .await
            .unwrap()
    );
    assert_eq!(
        job_outcome(&db.owner, second_lease.id).await,
        (
            "cancelled".to_owned(),
            Some("file_object_retired".to_owned())
        )
    );
    // The stable D0 file job may be requeued after the stale lease is
    // fenced.  A fresh object UUID remains publishable for the same file.
    let requeued_id = db
        .store
        .enqueue_job(
            "file_download",
            &format!("file:{file_id}"),
            Some(f.workspace_a),
            Some(f.channel_a),
            Some(current.id),
            json!({"file_id": file_id}),
        )
        .await
        .unwrap();
    assert_eq!(requeued_id, second_lease.id);
    let third_lease = db
        .store
        .claim_job(
            "synthetic-file-worker",
            &["file_download".to_owned()],
            Duration::seconds(30),
        )
        .await
        .unwrap()
        .expect("fresh file lease after stale UUID fence");
    assert_eq!(third_lease.id, second_lease.id);
    assert_eq!(third_lease.message_id, Some(current.id));
    assert!(
        publish(&db, &third_lease, file_id, new_object, checksum)
            .await
            .unwrap()
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT object_ref FROM files WHERE id = $1")
            .bind(file_id)
            .fetch_one(&db.owner)
            .await
            .unwrap(),
        new_object
    );
    // A duplicate acknowledgement is fenced after the pending work item was
    // consumed, and it cannot clear the newly committed current object.
    assert!(
        !db.store
            .acknowledge_file_object_purged(file_id, old_object)
            .await
            .unwrap()
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT object_ref FROM files WHERE id = $1")
            .bind(file_id)
            .fetch_one(&db.owner)
            .await
            .unwrap(),
        new_object
    );
}

#[tokio::test]
#[ignore = "requires dedicated synthetic PostgreSQL"]
async fn postgres_file_completion_rejects_object_current_on_other_file() {
    let db = setup().await;
    let f = &db.fixture;
    let owner_object = "cccccccc-cccc-4ccc-8ccc-cccccccccccf";
    let replacement_object = "dddddddd-dddd-4ddd-8ddd-dddddddddddf";
    let checksum = [0x32_u8; 32];
    let owner_file = FileInput {
        slack_file_id: "F_SYN_OBJECT_OWNER".to_owned(),
        name: "owner.bin".to_owned(),
        mime_type: Some("application/octet-stream".to_owned()),
        size: Some(4),
    };
    db.store
        .apply_event(event(
            f.workspace_a,
            "object-owner-upsert",
            "T_SYN_A",
            "C_SYN_A",
            "1700000430.000001",
            "1700000430.000001",
            SourceKind::Event,
            upsert("object owner", "U_SYN_A", None, vec![owner_file]),
        ))
        .await
        .unwrap();
    let owner_message = message_row(&db.owner, f.workspace_a, "1700000430.000001").await;
    let owner_file_id: Uuid =
        sqlx::query_scalar("SELECT file_id FROM message_files WHERE message_id = $1")
            .bind(owner_message.id)
            .fetch_one(&db.owner)
            .await
            .unwrap();
    let owner_lease = db
        .store
        .claim_job(
            "synthetic-file-worker",
            &["file_download".to_owned()],
            Duration::seconds(30),
        )
        .await
        .unwrap()
        .expect("owner file lease");
    assert!(
        publish(&db, &owner_lease, owner_file_id, owner_object, checksum)
            .await
            .unwrap()
    );

    let candidate_file = FileInput {
        slack_file_id: "F_SYN_OBJECT_CANDIDATE".to_owned(),
        name: "candidate.bin".to_owned(),
        mime_type: Some("application/octet-stream".to_owned()),
        size: Some(4),
    };
    db.store
        .apply_event(event(
            f.workspace_a,
            "object-candidate-upsert",
            "T_SYN_A",
            "C_SYN_A",
            "1700000431.000001",
            "1700000431.000001",
            SourceKind::Event,
            upsert("object candidate", "U_SYN_A", None, vec![candidate_file]),
        ))
        .await
        .unwrap();
    let candidate_message = message_row(&db.owner, f.workspace_a, "1700000431.000001").await;
    let candidate_file_id: Uuid =
        sqlx::query_scalar("SELECT file_id FROM message_files WHERE message_id = $1")
            .bind(candidate_message.id)
            .fetch_one(&db.owner)
            .await
            .unwrap();
    let candidate_lease = db
        .store
        .claim_job(
            "synthetic-file-worker",
            &["file_download".to_owned()],
            Duration::seconds(30),
        )
        .await
        .unwrap()
        .expect("candidate file lease");
    assert_eq!(candidate_lease.message_id, Some(candidate_message.id));
    assert!(
        !publish(
            &db,
            &candidate_lease,
            candidate_file_id,
            owner_object,
            checksum
        )
        .await
        .unwrap()
    );
    // The ledger allows one object for one Slack file only.
    assert_eq!(
        job_outcome(&db.owner, candidate_lease.id).await,
        (
            "cancelled".to_owned(),
            Some("file_object_unregistered".to_owned())
        )
    );
    assert_eq!(
        sqlx::query_scalar::<_, Option<String>>("SELECT object_ref FROM files WHERE id = $1")
            .bind(candidate_file_id)
            .fetch_one(&db.owner)
            .await
            .unwrap(),
        None
    );

    let requeued_id = db
        .store
        .enqueue_job(
            "file_download",
            &format!("file:{candidate_file_id}"),
            Some(f.workspace_a),
            Some(f.channel_a),
            Some(candidate_message.id),
            json!({"file_id": candidate_file_id}),
        )
        .await
        .unwrap();
    assert_eq!(requeued_id, candidate_lease.id);
    let replacement_lease = db
        .store
        .claim_job(
            "synthetic-file-worker",
            &["file_download".to_owned()],
            Duration::seconds(30),
        )
        .await
        .unwrap()
        .expect("replacement file lease");
    assert!(
        publish(
            &db,
            &replacement_lease,
            candidate_file_id,
            replacement_object,
            checksum
        )
        .await
        .unwrap()
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT object_ref FROM files WHERE id = $1")
            .bind(candidate_file_id)
            .fetch_one(&db.owner)
            .await
            .unwrap(),
        replacement_object
    );
}

#[tokio::test]
#[ignore = "requires dedicated synthetic PostgreSQL"]
async fn postgres_shared_file_purge_waits_until_last_message_is_deleted() {
    let db = setup().await;
    let f = &db.fixture;
    let file = FileInput {
        slack_file_id: "F_SYN_SHARED_PURGE".to_owned(),
        name: "shared.bin".to_owned(),
        mime_type: Some("application/octet-stream".to_owned()),
        size: Some(5),
    };
    let object_ref = "cccccccc-cccc-4ccc-8ccc-cccccccccccf";
    let checksum = [0x42_u8; 32];
    db.store
        .apply_event(event(
            f.workspace_a,
            "shared-upsert-one",
            "T_SYN_A",
            "C_SYN_A",
            "1700000410.000001",
            "1700000410.000001",
            SourceKind::Event,
            upsert("共有添付の一つ目", "U_SYN_A", None, vec![file.clone()]),
        ))
        .await
        .unwrap();
    let first = message_row(&db.owner, f.workspace_a, "1700000410.000001").await;
    let file_id: Uuid =
        sqlx::query_scalar("SELECT file_id FROM message_files WHERE message_id = $1")
            .bind(first.id)
            .fetch_one(&db.owner)
            .await
            .unwrap();
    db.store
        .apply_event(event(
            f.workspace_a,
            "shared-upsert-two",
            "T_SYN_A",
            "C_SYN_A",
            "1700000411.000001",
            "1700000411.000001",
            SourceKind::Event,
            upsert("共有添付の二つ目", "U_SYN_A", None, vec![file]),
        ))
        .await
        .unwrap();
    let second = message_row(&db.owner, f.workspace_a, "1700000411.000001").await;
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM message_files WHERE file_id = $1")
            .bind(file_id)
            .fetch_one(&db.owner)
            .await
            .unwrap(),
        2
    );

    db.store
        .apply_event(event(
            f.workspace_a,
            "shared-delete-one",
            "T_SYN_A",
            "C_SYN_A",
            "1700000410.000001",
            "1700000412.000001",
            SourceKind::Event,
            Change::Delete,
        ))
        .await
        .unwrap();
    let first_purge = db
        .store
        .claim_job(
            "synthetic-purge-worker",
            &["purge_message".to_owned()],
            Duration::seconds(30),
        )
        .await
        .unwrap()
        .expect("first shared purge job");
    assert_eq!(
        db.store
            .purge_message(first_purge.id, first_purge.lease_token)
            .await
            .unwrap()
            .unwrap()
            .status,
        PurgeStatus::Completed
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM message_files WHERE file_id = $1")
            .bind(file_id)
            .fetch_one(&db.owner)
            .await
            .unwrap(),
        1
    );
    // The file was still pending when the first message was purged.  Its
    // stable download job must follow the remaining visible message instead
    // of being cancelled with the deleted source.
    let file_lease = db
        .store
        .claim_job(
            "synthetic-file-worker",
            &["file_download".to_owned()],
            Duration::seconds(30),
        )
        .await
        .unwrap()
        .expect("rebound shared file job");
    assert_eq!(file_lease.message_id, Some(second.id));
    assert!(
        publish(&db, &file_lease, file_id, object_ref, checksum)
            .await
            .unwrap()
    );
    assert_eq!(
        db.store
            .file_delivery_record(&db.auth_a, f.workspace_a, file_id)
            .await
            .unwrap()
            .object_ref,
        object_ref
    );

    db.store
        .apply_event(event(
            f.workspace_a,
            "shared-delete-two",
            "T_SYN_A",
            "C_SYN_A",
            "1700000411.000001",
            "1700000413.000001",
            SourceKind::Event,
            Change::Delete,
        ))
        .await
        .unwrap();
    let second_purge = db
        .store
        .claim_job(
            "synthetic-purge-worker",
            &["purge_message".to_owned()],
            Duration::seconds(30),
        )
        .await
        .unwrap()
        .expect("second shared purge job");
    assert_eq!(
        db.store
            .purge_message(second_purge.id, second_purge.lease_token)
            .await
            .unwrap()
            .unwrap()
            .status,
        PurgeStatus::RetryPendingExternalObject
    );
    assert!(
        db.store
            .acknowledge_file_object_purged(file_id, object_ref)
            .await
            .unwrap()
    );
    let final_purge = db
        .store
        .claim_job(
            "synthetic-purge-worker",
            &["purge_message".to_owned()],
            Duration::seconds(30),
        )
        .await
        .unwrap()
        .expect("final shared purge job");
    assert_eq!(
        db.store
            .purge_message(final_purge.id, final_purge.lease_token)
            .await
            .unwrap()
            .unwrap()
            .status,
        PurgeStatus::Completed
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM files WHERE id = $1")
            .bind(file_id)
            .fetch_one(&db.owner)
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
#[ignore = "requires dedicated synthetic PostgreSQL"]
async fn postgres_http_mock_history_replies_checkpoint_metadata_and_replay_are_durable() {
    let db = setup().await;
    let f = &db.fixture;
    let team_id = "T_SYN_A";
    let channel_id = "C_SYN_A";
    let workspace_slug = "synthetic-workspace";
    let mapping = ImportMapping::single(f.workspace_a, f.channel_a, team_id, channel_id)
        .expect("synthetic HTTP import mapping");
    let provenance = ImportProvenance::new(
        "slack:mock-history",
        "2026-09-22T00:00:00Z",
        SourceKind::History,
    )
    .expect("synthetic HTTP provenance");
    let checkpoint_key = "http:synthetic-history";
    let parent = json!({
        "type": "message",
        "team": team_id,
        "channel": channel_id,
        "user": "U_SYN_A",
        "text": "HTTP mock parent",
        "ts": "1700000600.000001"
    });
    let reply = json!({
        "type": "message",
        "team": team_id,
        "channel": channel_id,
        "user": "U_SYN_A",
        "text": "HTTP mock reply",
        "ts": "1700000600.000002",
        "thread_ts": "1700000600.000001"
    });
    let (base_url, server) = http_mock_server(vec![
        slack_auth_response(team_id, workspace_slug),
        slack_info_response(team_id, channel_id),
        slack_history_response(vec![parent.clone()], Some("http-cursor-1")),
        slack_history_response(vec![reply.clone()], None),
    ])
    .await;
    let mut source = mock_source(&base_url, team_id, channel_id);
    source.probe().await.expect("HTTP mock Slack preflight");
    let mut store = PgImportStore(db.store.clone());
    let report = run_import(
        &mut source,
        &mut store,
        &ImportParser::default(),
        &mapping,
        SourceKind::History,
        provenance.clone(),
        checkpoint_key,
        ImportRunOptions {
            request_kind: mock_history_kind(),
            ..ImportRunOptions::default()
        },
    )
    .await
    .expect("HTTP mock history import");
    assert_eq!(report.pages_committed, 2);
    assert_eq!(report.last_checkpoint, None);
    assert_eq!(report.page_reports.len(), 2);
    assert!(
        report
            .page_reports
            .iter()
            .all(|page| page.coverage.complete)
    );

    let requests = server.await.expect("HTTP mock server");
    assert_eq!(requests.len(), 4);
    assert!(requests[0].contains("auth.test"));
    assert!(requests[1].contains("conversations.info"));
    assert!(requests[2].contains("conversations.history"));
    assert!(!requests[2].contains("cursor=http-cursor-1"));
    assert!(requests[3].contains("cursor=http-cursor-1"));

    let checkpoint = sqlx::query(
        "SELECT next_cursor, committed_boundary, state
         FROM ingest_checkpoints
         WHERE workspace_id = $1 AND channel_id = $2 AND checkpoint_key = $3",
    )
    .bind(f.workspace_a)
    .bind(f.channel_a)
    .bind(checkpoint_key)
    .fetch_one(&db.owner)
    .await
    .expect("HTTP import checkpoint");
    assert_eq!(
        checkpoint
            .try_get::<Option<String>, _>("next_cursor")
            .unwrap(),
        None
    );
    assert_eq!(
        checkpoint
            .try_get::<Option<String>, _>("committed_boundary")
            .unwrap()
            .as_deref(),
        Some("1700000600.000002")
    );
    assert_eq!(
        checkpoint.try_get::<String, _>("state").unwrap(),
        "complete"
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM import_page_reports
             WHERE workspace_id = $1 AND channel_id = $2 AND checkpoint_key = $3",
        )
        .bind(f.workspace_a)
        .bind(f.channel_a)
        .bind(checkpoint_key)
        .fetch_one(&db.owner)
        .await
        .unwrap(),
        2
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM event_inbox
             WHERE workspace_id = $1 AND source_kind = 'history'",
        )
        .bind(f.workspace_a)
        .fetch_one(&db.owner)
        .await
        .unwrap(),
        2
    );

    let parent_row = message_row(&db.owner, f.workspace_a, "1700000600.000001").await;
    let reply_row = message_row(&db.owner, f.workspace_a, "1700000600.000002").await;
    assert_eq!(
        db.store
            .message(&db.auth_a, f.workspace_a, parent_row.id)
            .await
            .unwrap()
            .body
            .text,
        "HTTP mock parent"
    );
    let thread = db
        .store
        .thread(
            &db.auth_a,
            f.workspace_a,
            reply_row.id,
            PageRequest {
                limit: 20,
                cursor: None,
            },
        )
        .await
        .expect("HTTP mock thread read");
    assert_eq!(
        thread.parent.expect("HTTP mock thread parent").body.text,
        "HTTP mock parent"
    );
    assert_eq!(thread.replies.items.len(), 1);
    assert_eq!(thread.replies.items[0].body.text, "HTTP mock reply");

    // Fetch the same HTTP pages again.  The source hashes and stable parser
    // event IDs must make this a duplicate replay, not a second message/report.
    let (base_url, replay_server) = http_mock_server(vec![
        slack_auth_response(team_id, workspace_slug),
        slack_info_response(team_id, channel_id),
        slack_history_response(vec![parent], Some("http-cursor-1")),
        slack_history_response(vec![reply], None),
    ])
    .await;
    let mut replay_source = mock_source(&base_url, team_id, channel_id);
    replay_source
        .probe()
        .await
        .expect("HTTP mock replay preflight");
    let mut replay_store = PgImportStore(db.store.clone());
    let replay = run_import(
        &mut replay_source,
        &mut replay_store,
        &ImportParser::default(),
        &mapping,
        SourceKind::History,
        provenance,
        checkpoint_key,
        ImportRunOptions {
            request_kind: mock_history_kind(),
            ..ImportRunOptions::default()
        },
    )
    .await
    .expect("HTTP mock duplicate replay");
    assert_eq!(replay.pages_committed, 2);
    assert_eq!(replay.last_checkpoint, None);
    assert_eq!(replay_server.await.expect("HTTP replay server").len(), 4);
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM import_page_reports
             WHERE workspace_id = $1 AND channel_id = $2 AND checkpoint_key = $3",
        )
        .bind(f.workspace_a)
        .bind(f.channel_a)
        .bind(checkpoint_key)
        .fetch_one(&db.owner)
        .await
        .unwrap(),
        2
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM messages
             WHERE workspace_id = $1 AND channel_id = $2
               AND source_ts LIKE '1700000600.%'",
        )
        .bind(f.workspace_a)
        .bind(f.channel_a)
        .fetch_one(&db.owner)
        .await
        .unwrap(),
        2
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>(
            "SELECT state FROM ingest_checkpoints
             WHERE workspace_id = $1 AND channel_id = $2 AND checkpoint_key = $3",
        )
        .bind(f.workspace_a)
        .bind(f.channel_a)
        .bind(checkpoint_key)
        .fetch_one(&db.owner)
        .await
        .unwrap(),
        "complete"
    );
}

#[tokio::test]
#[ignore = "requires dedicated synthetic PostgreSQL"]
async fn postgres_scoped_http_history_replies_preserve_limited_coverage_and_scope() {
    let db = setup().await;
    let f = &db.fixture;
    let team_id = "T_SYN_A";
    let channel_id = "C_SYN_A";
    let workspace_slug = "synthetic-workspace";
    let oldest = ts("1700000599.000000");
    let latest = ts("1700000601.000000");
    let root_ts = "1700000600.000001";
    let history_key = "slack:v1:team=T_SYN_A:channel=C_SYN_A:kind=history:oldest=1700000599.000000:latest=1700000601.000000";
    let history_scope = ImportScope::new(
        history_key,
        team_id,
        channel_id,
        "history",
        Some(oldest.clone()),
        Some(latest.clone()),
        None,
    )
    .expect("synthetic history scope");
    let parent = json!({
        "type": "message",
        "team": team_id,
        "channel": channel_id,
        "user": "U_SYN_A",
        "text": "scoped HTTP parent",
        "ts": root_ts
    });
    let (base_url, history_server) = http_mock_server(vec![
        slack_auth_response(team_id, workspace_slug),
        slack_info_response(team_id, channel_id),
        slack_page_response(vec![parent.clone()], Some("history-conflict-cursor"), false),
        slack_page_response(
            vec![json!({
                "type": "message",
                "team": team_id,
                "channel": channel_id,
                "user": "U_SYN_A",
                "text": "scoped HTTP parent conflicting body",
                "ts": root_ts
            })],
            None,
            true,
        ),
    ])
    .await;
    let mut source = mock_source(&base_url, team_id, channel_id);
    source.probe().await.expect("scoped history preflight");
    let mapping = ImportMapping::single(f.workspace_a, f.channel_a, team_id, channel_id)
        .expect("scoped HTTP mapping");
    let mut store = PgImportStore(db.store.clone());
    let history = run_import(
        &mut source,
        &mut store,
        &ImportParser::default(),
        &mapping,
        SourceKind::History,
        ImportProvenance::new(
            "slack:conversations.history",
            "2026-09-22T00:00:00Z",
            SourceKind::History,
        )
        .expect("history provenance"),
        history_scope.scope_key.clone(),
        ImportRunOptions {
            request_kind: mock_history_kind(),
            scope: Some(history_scope.clone()),
            ..ImportRunOptions::default()
        },
    )
    .await
    .expect("scoped limited history import");
    assert!(history.enumeration_complete);
    assert!(history.source_limited);
    assert!(history.store_uncertain > 0);
    assert_eq!(history.pages_committed, 2);
    let history_requests = history_server.await.expect("scoped history server");
    assert_eq!(history_requests.len(), 4);
    assert!(history_requests[2].contains("conversations.history"));
    assert!(history_requests[3].contains("cursor=history-conflict-cursor"));

    let history_status = sqlx::query(
        "SELECT enumeration_complete, source_limited, coverage_state, uncertain_count
         FROM import_scopes
         WHERE workspace_id = $1 AND channel_id = $2 AND scope_key = $3",
    )
    .bind(f.workspace_a)
    .bind(f.channel_a)
    .bind(&history_scope.scope_key)
    .fetch_one(&db.owner)
    .await
    .expect("history scope status");
    assert!(
        history_status
            .try_get::<bool, _>("enumeration_complete")
            .unwrap()
    );
    assert!(history_status.try_get::<bool, _>("source_limited").unwrap());
    assert_eq!(
        history_status
            .try_get::<String, _>("coverage_state")
            .unwrap(),
        "partial"
    );
    assert!(history_status.try_get::<i64, _>("uncertain_count").unwrap() > 0);
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM import_thread_roots r
             JOIN import_scopes s ON s.id = r.scope_id
             WHERE s.scope_key = $1",
        )
        .bind(&history_scope.scope_key)
        .fetch_one(&db.owner)
        .await
        .unwrap(),
        1
    );
    let conflicted_root = sqlx::query(
        "SELECT state, body_text
         FROM messages
         WHERE workspace_id = $1 AND channel_id = $2 AND source_ts = $3",
    )
    .bind(f.workspace_a)
    .bind(f.channel_a)
    .bind(root_ts)
    .fetch_one(&db.owner)
    .await
    .expect("conflicted root remains addressable");
    assert_eq!(
        conflicted_root.try_get::<String, _>("state").unwrap(),
        "uncertain"
    );
    assert_eq!(
        conflicted_root
            .try_get::<Option<String>, _>("body_text")
            .unwrap(),
        None
    );

    let replies_key = "slack:v1:team=T_SYN_A:channel=C_SYN_A:kind=replies:root=1700000600.000001:oldest=1700000599.000000:latest=1700000601.000000";
    let replies_scope = ImportScope::new(
        replies_key,
        team_id,
        channel_id,
        "replies",
        Some(oldest),
        Some(latest),
        Some(ts(root_ts)),
    )
    .expect("synthetic replies scope");
    let reply = json!({
        "type": "message",
        "team": team_id,
        "channel": channel_id,
        "user": "U_SYN_A",
        "text": "scoped HTTP reply",
        "ts": "1700000600.000002",
        "thread_ts": root_ts
    });
    let (base_url, replies_server) = http_mock_server(vec![
        slack_auth_response(team_id, workspace_slug),
        slack_info_response(team_id, channel_id),
        slack_replies_response(vec![parent, reply], None),
    ])
    .await;
    let mut replies_source = mock_source(&base_url, team_id, channel_id);
    replies_source
        .probe()
        .await
        .expect("scoped replies preflight");
    let mut replies_store = PgImportStore(db.store.clone());
    let replies = run_import(
        &mut replies_source,
        &mut replies_store,
        &ImportParser::default(),
        &mapping,
        SourceKind::History,
        ImportProvenance::new(
            "slack:conversations.replies",
            "2026-09-22T00:00:01Z",
            SourceKind::History,
        )
        .expect("replies provenance"),
        replies_scope.scope_key.clone(),
        ImportRunOptions {
            request_kind: mock_replies_kind(root_ts),
            scope: Some(replies_scope.clone()),
            scope_link: Some(
                ImportScopeLink::new(history_scope.scope_key.clone()).expect("history scope link"),
            ),
            ..ImportRunOptions::default()
        },
    )
    .await
    .expect("scoped replies import");
    assert!(replies.enumeration_complete);
    assert!(replies.store_uncertain > 0);
    assert!(!replies.source_limited);
    assert_eq!(replies.pages_committed, 1);
    let replies_requests = replies_server.await.expect("scoped replies server");
    assert!(replies_requests[2].contains("conversations.replies"));

    let aggregate = db
        .store
        .load_import_scope_status(f.workspace_a, f.channel_a, &history_scope.scope_key, true)
        .await
        .expect("scoped aggregate status");
    assert_eq!(aggregate.scope_count, 2);
    assert!(aggregate.enumeration_complete);
    assert!(aggregate.source_limited);
    assert!(aggregate.partial);
    assert_eq!(aggregate.report_count, 3);
    assert!(aggregate.uncertain > 0);
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM messages
             WHERE workspace_id = $1 AND channel_id = $2
               AND source_ts LIKE '1700000600.%'",
        )
        .bind(f.workspace_a)
        .bind(f.channel_a)
        .fetch_one(&db.owner)
        .await
        .unwrap(),
        2
    );
    let final_messages = sqlx::query(
        "SELECT source_ts, state, body_text
         FROM messages
         WHERE workspace_id = $1 AND channel_id = $2
           AND source_ts LIKE '1700000600.%'
         ORDER BY source_ts",
    )
    .bind(f.workspace_a)
    .bind(f.channel_a)
    .fetch_all(&db.owner)
    .await
    .expect("final conflicted thread rows");
    assert_eq!(final_messages.len(), 2);
    assert_eq!(
        final_messages[0].try_get::<String, _>("state").unwrap(),
        "uncertain"
    );
    assert_eq!(
        final_messages[0]
            .try_get::<Option<String>, _>("body_text")
            .unwrap(),
        None
    );
    assert_eq!(
        final_messages[1].try_get::<String, _>("state").unwrap(),
        "visible"
    );
    assert_eq!(
        final_messages[1]
            .try_get::<Option<String>, _>("body_text")
            .unwrap()
            .as_deref(),
        Some("scoped HTTP reply")
    );
}

#[tokio::test]
#[ignore = "requires dedicated synthetic PostgreSQL"]
async fn postgres_unavailable_thread_requires_explicit_retry_and_preserves_boundary() {
    let db = setup().await;
    let f = &db.fixture;
    let team_id = "T_SYN_A";
    let channel_id = "C_SYN_A";
    let workspace_slug = "synthetic-workspace";
    let root_ts = "1700000620.000001";
    let scope_key = "slack:v1:team=T_SYN_A:channel=C_SYN_A:kind=replies:root=1700000620.000001:oldest=1700000619.000000:latest=1700000621.000000";
    let scope = ImportScope::new(
        scope_key,
        team_id,
        channel_id,
        "replies",
        Some(ts("1700000619.000000")),
        Some(ts("1700000621.000000")),
        Some(ts(root_ts)),
    )
    .expect("synthetic unavailable scope");
    let mapping = ImportMapping::single(f.workspace_a, f.channel_a, team_id, channel_id)
        .expect("unavailable mapping");
    let parent = json!({
        "type": "message",
        "team": team_id,
        "channel": channel_id,
        "user": "U_SYN_A",
        "text": "retry parent",
        "ts": root_ts
    });
    let (base_url, first_server) = http_mock_server(vec![
        slack_auth_response(team_id, workspace_slug),
        slack_info_response(team_id, channel_id),
        slack_replies_response(vec![parent.clone()], Some("resume-cursor")),
    ])
    .await;
    let mut source = mock_source(&base_url, team_id, channel_id);
    source.probe().await.expect("unavailable seed preflight");
    let mut import_store = PgImportStore(db.store.clone());
    let first_error = run_import(
        &mut source,
        &mut import_store,
        &ImportParser::default(),
        &mapping,
        SourceKind::History,
        ImportProvenance::new(
            "slack:conversations.replies",
            "2026-09-22T00:00:00Z",
            SourceKind::History,
        )
        .expect("unavailable seed provenance"),
        scope.scope_key.clone(),
        ImportRunOptions {
            request_kind: mock_replies_kind(root_ts),
            scope: Some(scope.clone()),
            max_pages: 1,
            ..ImportRunOptions::default()
        },
    )
    .await
    .expect_err("seed must stop after saving a resumable page");
    assert!(matches!(
        first_error,
        ImportRunError::Source(SourceError::PageLimitExceeded)
    ));
    assert_eq!(
        first_server.await.expect("unavailable seed server").len(),
        3
    );
    let boundary_before_unavailable = sqlx::query_scalar::<_, Option<String>>(
        "SELECT committed_boundary FROM ingest_checkpoints
         WHERE workspace_id = $1 AND channel_id = $2 AND checkpoint_key = $3",
    )
    .bind(f.workspace_a)
    .bind(f.channel_a)
    .bind(&scope.scope_key)
    .fetch_one(&db.owner)
    .await
    .unwrap();
    assert_eq!(boundary_before_unavailable.as_deref(), Some(root_ts));

    db.store
        .mark_import_thread_unavailable(f.workspace_a, f.channel_a, scope.clone())
        .await
        .expect("persist unavailable thread");
    let unavailable = sqlx::query(
        "SELECT state, next_cursor, committed_boundary
         FROM ingest_checkpoints
         WHERE workspace_id = $1 AND channel_id = $2 AND checkpoint_key = $3",
    )
    .bind(f.workspace_a)
    .bind(f.channel_a)
    .bind(&scope.scope_key)
    .fetch_one(&db.owner)
    .await
    .unwrap();
    assert_eq!(
        unavailable.try_get::<String, _>("state").unwrap(),
        "unavailable"
    );
    assert_eq!(
        unavailable
            .try_get::<Option<String>, _>("next_cursor")
            .unwrap(),
        None
    );
    assert_eq!(
        unavailable
            .try_get::<Option<String>, _>("committed_boundary")
            .unwrap()
            .as_deref(),
        Some(root_ts)
    );

    db.store
        .retry_import_thread(f.workspace_a, f.channel_a, scope.clone())
        .await
        .expect("explicitly reopen unavailable thread");
    let active = sqlx::query(
        "SELECT state, next_cursor, committed_boundary
         FROM ingest_checkpoints
         WHERE workspace_id = $1 AND channel_id = $2 AND checkpoint_key = $3",
    )
    .bind(f.workspace_a)
    .bind(f.channel_a)
    .bind(&scope.scope_key)
    .fetch_one(&db.owner)
    .await
    .unwrap();
    assert_eq!(active.try_get::<String, _>("state").unwrap(), "active");
    assert_eq!(
        active.try_get::<Option<String>, _>("next_cursor").unwrap(),
        None
    );
    assert_eq!(
        active
            .try_get::<Option<String>, _>("committed_boundary")
            .unwrap()
            .as_deref(),
        Some(root_ts)
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM import_scope_failures f
             JOIN import_scopes s ON s.id = f.scope_id
             WHERE s.scope_key = $1 AND f.resolved_at IS NULL",
        )
        .bind(&scope.scope_key)
        .fetch_one(&db.owner)
        .await
        .unwrap(),
        1
    );

    let reply = json!({
        "type": "message",
        "team": team_id,
        "channel": channel_id,
        "user": "U_SYN_A",
        "text": "retry reply",
        "ts": "1700000620.000002",
        "thread_ts": root_ts
    });
    let (base_url, retry_server) = http_mock_server(vec![
        slack_auth_response(team_id, workspace_slug),
        slack_info_response(team_id, channel_id),
        slack_replies_response(vec![parent, reply], None),
    ])
    .await;
    let mut retry_source = mock_source(&base_url, team_id, channel_id);
    retry_source.probe().await.expect("retry preflight");
    let mut retry_store = PgImportStore(db.store.clone());
    let retry = run_import(
        &mut retry_source,
        &mut retry_store,
        &ImportParser::default(),
        &mapping,
        SourceKind::History,
        ImportProvenance::new(
            "slack:conversations.replies",
            "2026-09-22T00:00:01Z",
            SourceKind::History,
        )
        .expect("retry provenance"),
        scope.scope_key.clone(),
        ImportRunOptions {
            request_kind: mock_replies_kind(root_ts),
            scope: Some(scope.clone()),
            ..ImportRunOptions::default()
        },
    )
    .await
    .expect("explicit retry succeeds");
    assert!(retry.enumeration_complete);
    assert!(retry_server.await.expect("retry server")[2].contains("conversations.replies"));
    let final_checkpoint = sqlx::query(
        "SELECT state, next_cursor, committed_boundary
         FROM ingest_checkpoints
         WHERE workspace_id = $1 AND channel_id = $2 AND checkpoint_key = $3",
    )
    .bind(f.workspace_a)
    .bind(f.channel_a)
    .bind(&scope.scope_key)
    .fetch_one(&db.owner)
    .await
    .unwrap();
    assert_eq!(
        final_checkpoint.try_get::<String, _>("state").unwrap(),
        "complete"
    );
    assert_eq!(
        final_checkpoint
            .try_get::<Option<String>, _>("next_cursor")
            .unwrap(),
        None
    );
    assert_eq!(
        final_checkpoint
            .try_get::<Option<String>, _>("committed_boundary")
            .unwrap()
            .as_deref(),
        Some("1700000620.000002")
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM import_scope_failures f
             JOIN import_scopes s ON s.id = f.scope_id
             WHERE s.scope_key = $1 AND f.resolved_at IS NOT NULL",
        )
        .bind(&scope.scope_key)
        .fetch_one(&db.owner)
        .await
        .unwrap(),
        1
    );
}

#[tokio::test]
#[ignore = "requires dedicated synthetic PostgreSQL"]
async fn postgres_http_mock_cursor_expiry_persists_active_null_after_retry_failure() {
    let db = setup().await;
    let f = &db.fixture;
    let team_id = "T_SYN_A";
    let channel_id = "C_SYN_A";
    let workspace_slug = "synthetic-workspace";
    let mapping = ImportMapping::single(f.workspace_a, f.channel_a, team_id, channel_id)
        .expect("synthetic expiry mapping");
    let provenance = ImportProvenance::new(
        "slack:mock-history-expiry",
        "2026-09-22T00:00:00Z",
        SourceKind::History,
    )
    .expect("synthetic expiry provenance");
    let checkpoint_key = "http:synthetic-expiry";
    let (base_url, first_server) = http_mock_server(vec![
        slack_auth_response(team_id, workspace_slug),
        slack_info_response(team_id, channel_id),
        slack_history_response(
            vec![json!({
                "type": "message",
                "team": team_id,
                "channel": channel_id,
                "user": "U_SYN_A",
                "text": "active boundary",
                "ts": "1700000610.000001"
            })],
            Some("expired-cursor"),
        ),
    ])
    .await;
    let mut source = mock_source(&base_url, team_id, channel_id);
    source.probe().await.expect("expiry seed preflight");
    let mut store = PgImportStore(db.store.clone());
    let first_error = run_import(
        &mut source,
        &mut store,
        &ImportParser::default(),
        &mapping,
        SourceKind::History,
        provenance.clone(),
        checkpoint_key,
        ImportRunOptions {
            request_kind: mock_history_kind(),
            max_pages: 1,
            ..ImportRunOptions::default()
        },
    )
    .await
    .expect_err("bounded seed must stop after its active page");
    assert!(matches!(
        first_error,
        ImportRunError::Source(SourceError::PageLimitExceeded)
    ));
    assert_eq!(first_server.await.expect("expiry seed server").len(), 3);
    assert_eq!(
        sqlx::query_scalar::<_, Option<String>>(
            "SELECT next_cursor FROM ingest_checkpoints
             WHERE workspace_id = $1 AND channel_id = $2 AND checkpoint_key = $3",
        )
        .bind(f.workspace_a)
        .bind(f.channel_a)
        .bind(checkpoint_key)
        .fetch_one(&db.owner)
        .await
        .unwrap()
        .as_deref(),
        Some("expired-cursor")
    );

    // The first invalid_cursor marks the durable checkpoint active with a NULL
    // next cursor.  The restart then fails too, and must not turn that marker
    // into a completed checkpoint or erase the last committed boundary.
    let (base_url, failure_server) = http_mock_server(vec![
        slack_auth_response(team_id, workspace_slug),
        slack_info_response(team_id, channel_id),
        slack_invalid_cursor_response(),
        slack_invalid_cursor_response(),
    ])
    .await;
    let mut failing_source = mock_source(&base_url, team_id, channel_id);
    failing_source
        .probe()
        .await
        .expect("expiry failure preflight");
    let mut failing_store = PgImportStore(db.store.clone());
    let failure = run_import(
        &mut failing_source,
        &mut failing_store,
        &ImportParser::default(),
        &mapping,
        SourceKind::History,
        provenance,
        checkpoint_key,
        ImportRunOptions {
            initial_cursor: Some("expired-cursor".to_owned()),
            max_cursor_recoveries: 1,
            request_kind: mock_history_kind(),
            ..ImportRunOptions::default()
        },
    )
    .await
    .expect_err("restarted cursor must fail at the HTTP boundary");
    assert!(matches!(
        failure,
        ImportRunError::Source(SourceError::CursorExpired)
    ));
    let failure_requests = failure_server.await.expect("expiry failure server");
    assert_eq!(failure_requests.len(), 4);
    assert!(failure_requests[2].contains("cursor=expired-cursor"));
    assert!(!failure_requests[3].contains("cursor=expired-cursor"));

    let checkpoint = sqlx::query(
        "SELECT next_cursor, committed_boundary, state
         FROM ingest_checkpoints
         WHERE workspace_id = $1 AND channel_id = $2 AND checkpoint_key = $3",
    )
    .bind(f.workspace_a)
    .bind(f.channel_a)
    .bind(checkpoint_key)
    .fetch_one(&db.owner)
    .await
    .expect("durable expired checkpoint");
    assert_eq!(
        checkpoint
            .try_get::<Option<String>, _>("next_cursor")
            .unwrap(),
        None
    );
    assert_eq!(
        checkpoint
            .try_get::<Option<String>, _>("committed_boundary")
            .unwrap()
            .as_deref(),
        Some("1700000610.000001")
    );
    assert_eq!(checkpoint.try_get::<String, _>("state").unwrap(), "active");
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM import_page_reports
             WHERE workspace_id = $1 AND channel_id = $2 AND checkpoint_key = $3",
        )
        .bind(f.workspace_a)
        .bind(f.channel_a)
        .bind(checkpoint_key)
        .fetch_one(&db.owner)
        .await
        .unwrap(),
        1
    );
}

#[tokio::test]
#[ignore = "requires dedicated synthetic PostgreSQL"]
async fn postgres_user_names_come_only_from_authorized_references_with_priority() {
    let db = setup().await;
    let f = &db.fixture;
    // Owner-written legacy rows. The column grant mirrors the web-role grant
    // that migration 0021 requires before the application reads these names.
    sqlx::query(
        "GRANT SELECT (workspace_id, slack_user_id, display_name, deleted, is_bot)
         ON legacy_user_profiles TO slacklogger_app",
    )
    .execute(&db.owner)
    .await
    .expect("grant legacy name columns");
    let digest = "a".repeat(64);
    sqlx::query(
        "INSERT INTO legacy_user_profiles
            (workspace_id, slack_user_id, display_name, deleted, is_bot, is_app_user, source_sha256)
         VALUES ($1, 'UMENTIONLEG', ' Legacy Name ', false, false, false, $2),
                ($1, 'UMENTIONCUR', 'Old Legacy Name', false, false, false, $2),
                ($1, 'UMENTIONBLK', 'Blank Fallback', false, false, false, $2),
                ($1, 'UMENTIONBOT', 'Legacy Bot', false, true, false, $2),
                ($1, 'UUNREFERENCED', 'Never Shown', false, false, false, $2),
                ($1, 'UMENTIONREPLY', 'Reply Mention', false, false, false, $2)",
    )
    .bind(f.workspace_a)
    .bind(&digest)
    .execute(&db.owner)
    .await
    .expect("seed legacy rows for workspace A");
    sqlx::query(
        "INSERT INTO legacy_user_profiles
            (workspace_id, slack_user_id, display_name, deleted, is_bot, is_app_user, source_sha256)
         VALUES ($1, 'UMENTIONOTHER', 'Other Workspace Legacy', false, false, false, $2)",
    )
    .bind(f.workspace_b)
    .bind(&digest)
    .execute(&db.owner)
    .await
    .expect("seed legacy row for workspace B");
    sqlx::query(
        "INSERT INTO slack_users (workspace_id, slack_user_id, display_name, deleted)
         VALUES ($1, 'UAUTHORMSG', 'Author Name', false),
                ($1, 'UMENTIONCUR', 'Current Name', true),
                ($1, 'UMENTIONBLK', '   ', false),
                ($2, 'UMENTIONOTHER', 'Other Workspace Name', false)",
    )
    .bind(f.workspace_a)
    .bind(f.workspace_b)
    .execute(&db.owner)
    .await
    .expect("seed current Slack names");

    let root_ts = "1700000100.000001";
    for (event_id, source_ts, change) in [
        (
            "evt-names-root",
            root_ts,
            upsert(
                "<@UMENTIONCUR> <@UMENTIONLEG|old label> <@UMENTIONBLK> <@UMENTIONBOT> <@UMENTIONNON>",
                "UAUTHORMSG",
                None,
                Vec::new(),
            ),
        ),
        (
            "evt-names-other",
            "1700000200.000001",
            upsert(
                "<@UMENTIONOTHER> <!subteam^SAAAAAAAA|team> <#CABCDEFGH|general>",
                "UAUTHORMSG",
                None,
                Vec::new(),
            ),
        ),
        (
            "evt-names-reply",
            "1700000300.000001",
            upsert(
                "<@UMENTIONREPLY> <@UMENTIONCUR>",
                "UAUTHORMSG",
                Some(root_ts),
                Vec::new(),
            ),
        ),
    ] {
        assert_eq!(
            db.store
                .apply_event(event(
                    f.workspace_a,
                    event_id,
                    "T_SYN_A",
                    "C_SYN_A",
                    source_ts,
                    source_ts,
                    SourceKind::Event,
                    change,
                ))
                .await
                .unwrap(),
            ApplyOutcome::Applied
        );
    }

    let timeline = db
        .store
        .messages(
            &db.auth_a,
            f.workspace_a,
            f.channel_a,
            PageRequest {
                limit: 50,
                cursor: None,
            },
        )
        .await
        .unwrap();
    let names = &timeline.user_names;
    assert_eq!(
        names.get("UAUTHORMSG").map(String::as_str),
        Some("Author Name")
    );
    // A current name wins over the legacy name, and deleted accounts still resolve.
    assert_eq!(
        names.get("UMENTIONCUR").map(String::as_str),
        Some("Current Name")
    );
    assert_eq!(
        names.get("UMENTIONLEG").map(String::as_str),
        Some("Legacy Name")
    );
    // A blank current name falls through to the legacy name.
    assert_eq!(
        names.get("UMENTIONBLK").map(String::as_str),
        Some("Blank Fallback")
    );
    assert_eq!(
        names.get("UMENTIONBOT").map(String::as_str),
        Some("Legacy Bot")
    );
    // Unresolved, other-workspace, and unreferenced IDs are never returned.
    for absent in ["UMENTIONNON", "UMENTIONOTHER", "UUNREFERENCED", "SAAAAAAAA"] {
        assert!(!names.contains_key(absent), "unexpected name key");
    }
    assert!(!timeline.user_names_truncated);

    let root = message_row(&db.owner, f.workspace_a, root_ts).await;
    let thread = db
        .store
        .thread(
            &db.auth_a,
            f.workspace_a,
            root.id,
            PageRequest {
                limit: 50,
                cursor: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        thread.user_names.get("UMENTIONREPLY").map(String::as_str),
        Some("Reply Mention")
    );
    assert!(thread.user_names.contains_key("UMENTIONBOT"));
    assert!(!thread.user_names.contains_key("UMENTIONNON"));

    let search = db
        .store
        .search(
            &db.auth_a,
            f.workspace_a,
            SearchRequest {
                query: "UMENTIONREPLY".to_owned(),
                mode: SearchMode::Literal,
                channel_ids: Vec::new(),
                sender_ids: Vec::new(),
                from: None,
                to: None,
                limit: 20,
                cursor: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(search.items.len(), 1);
    assert_eq!(
        search.user_names.get("UMENTIONCUR").map(String::as_str),
        Some("Current Name")
    );
    assert!(!search.user_names.contains_key("UMENTIONOTHER"));

    // Workspace B has its own names: A's current and legacy rows are never used.
    assert_eq!(
        db.store
            .apply_event(event(
                f.workspace_b,
                "evt-names-b",
                "T_SYN_B",
                "C_SYN_B",
                "1700000400.000001",
                "1700000400.000001",
                SourceKind::Event,
                upsert(
                    "<@UMENTIONCUR> <@UMENTIONLEG> <@UMENTIONOTHER>",
                    "UAUTHORBEE",
                    None,
                    Vec::new(),
                ),
            ))
            .await
            .unwrap(),
        ApplyOutcome::Applied
    );
    let other = db
        .store
        .messages(
            &db.auth_b,
            f.workspace_b,
            f.channel_b,
            PageRequest {
                limit: 50,
                cursor: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        other.user_names.get("UMENTIONOTHER").map(String::as_str),
        Some("Other Workspace Name")
    );
    for foreign in ["UMENTIONCUR", "UMENTIONLEG", "UAUTHORMSG"] {
        assert!(
            !other.user_names.contains_key(foreign),
            "cross-workspace name"
        );
    }
}

#[tokio::test]
#[ignore = "requires dedicated synthetic PostgreSQL"]
async fn postgres_scope_status_excuses_only_deleted_file_gaps() {
    let db = setup().await;
    let f = &db.fixture;
    let team_id = "T_SYN_A";
    let channel_id = "C_SYN_A";
    let workspace_slug = "synthetic-workspace";
    let mapping = ImportMapping::single(f.workspace_a, f.channel_a, team_id, channel_id)
        .expect("deleted-file mapping");
    let parser = ImportParser::new(archive_sources::PUBLIC_COLLECTOR_PARSER_REVISION)
        .expect("public collector parser");
    // (window start, history files, reply files, gap is deleted files only)
    let cases: Vec<(i64, Value, Option<Value>, bool)> = vec![
        (
            1_700_002_000,
            json!([
                {"id": "F_SYN_DEL_A", "name": "a.txt", "mode": "tombstone"},
                {"id": "F_SYN_DEL_B", "name": "b.txt", "is_deleted": true}
            ]),
            None,
            true,
        ),
        (1_700_003_000, json!([{"id": "F_SYN_META_A"}]), None, false),
        (
            1_700_004_000,
            json!([
                {"id": "F_SYN_DEL_C", "name": "c.txt", "is_tombstoned": true},
                {"id": "F_SYN_META_B"}
            ]),
            None,
            false,
        ),
        (
            1_700_005_000,
            json!([{"id": "F_SYN_OK", "name": "ok.txt"}]),
            Some(json!([{"id": "F_SYN_DEL_D", "name": "d.txt", "mode": "tombstone"}])),
            true,
        ),
        // Slack's nameless stub for a file that no longer exists (parser v8).
        (
            1_700_006_000,
            json!([{"id": "F_SYN_STUB_A", "created": 1700006000, "timestamp": 1700006000,
                    "user": "U_SYN_A", "filetype": "", "file_access": "file_not_found"}]),
            None,
            true,
        ),
        // ... together with a nameless element that is not that stub.
        (
            1_700_007_000,
            json!([{"id": "F_SYN_STUB_B", "created": 1700007000, "timestamp": 1700007000,
                    "user": "U_SYN_A", "filetype": "", "file_access": "file_not_found"},
                   {"id": "F_SYN_META_C"}]),
            None,
            false,
        ),
    ];
    for (start, history_files, reply_files, deleted_only) in cases {
        let oldest = ts(&format!("{start}.000000"));
        let latest = ts(&format!("{}.000000", start + 2));
        let root_ts = format!("{}.000001", start + 1);
        let history_scope = ImportScope::new(
            format!("synthetic:deleted-files:history:{start}"),
            team_id,
            channel_id,
            "history",
            Some(oldest.clone()),
            Some(latest.clone()),
            None,
        )
        .expect("deleted-file history scope");
        let mut parent = json!({
            "type": "message",
            "team": team_id,
            "channel": channel_id,
            "user": "U_SYN_A",
            "text": "synthetic deleted-file parent",
            "ts": root_ts,
            "files": history_files
        });
        if reply_files.is_some() {
            parent["thread_ts"] = json!(root_ts);
            parent["reply_count"] = json!(1);
        }
        let (base_url, server) = http_mock_server(vec![
            slack_auth_response(team_id, workspace_slug),
            slack_info_response(team_id, channel_id),
            slack_page_response(vec![parent.clone()], None, false),
        ])
        .await;
        let mut source = mock_source(&base_url, team_id, channel_id);
        source
            .probe()
            .await
            .expect("deleted-file history preflight");
        let mut store = PgImportStore(db.store.clone());
        let history = run_import(
            &mut source,
            &mut store,
            &parser,
            &mapping,
            SourceKind::History,
            ImportProvenance::new(
                "slack:conversations.history",
                "2026-11-09T00:00:00Z",
                SourceKind::History,
            )
            .expect("history provenance"),
            history_scope.scope_key.clone(),
            ImportRunOptions {
                request_kind: SourceRequestKind::History {
                    oldest: Some(oldest.clone()),
                    latest: Some(latest.clone()),
                    inclusive: false,
                },
                scope: Some(history_scope.clone()),
                ..ImportRunOptions::default()
            },
        )
        .await
        .expect("deleted-file history import");
        assert!(history.enumeration_complete, "{start}");
        server.await.expect("deleted-file history server");
        if let Some(reply_files) = reply_files {
            let replies_scope = ImportScope::new(
                format!("synthetic:deleted-files:replies:{start}"),
                team_id,
                channel_id,
                "replies",
                Some(oldest.clone()),
                Some(latest.clone()),
                Some(ts(&root_ts)),
            )
            .expect("deleted-file replies scope");
            let reply = json!({
                "type": "message",
                "team": team_id,
                "channel": channel_id,
                "user": "U_SYN_A",
                "text": "synthetic deleted-file reply",
                "ts": format!("{}.000002", start + 1),
                "thread_ts": root_ts,
                "files": reply_files
            });
            let (base_url, server) = http_mock_server(vec![
                slack_auth_response(team_id, workspace_slug),
                slack_info_response(team_id, channel_id),
                slack_replies_response(vec![parent.clone(), reply], None),
            ])
            .await;
            let mut source = mock_source(&base_url, team_id, channel_id);
            source
                .probe()
                .await
                .expect("deleted-file replies preflight");
            let replies = run_import(
                &mut source,
                &mut store,
                &parser,
                &mapping,
                SourceKind::History,
                ImportProvenance::new(
                    "slack:conversations.replies",
                    "2026-11-09T00:00:01Z",
                    SourceKind::History,
                )
                .expect("replies provenance"),
                replies_scope.scope_key.clone(),
                ImportRunOptions {
                    request_kind: SourceRequestKind::Replies {
                        thread_ts: ts(&root_ts),
                        oldest: Some(oldest.clone()),
                        latest: Some(latest.clone()),
                        inclusive: false,
                    },
                    scope: Some(replies_scope.clone()),
                    scope_link: Some(
                        ImportScopeLink::new(history_scope.scope_key.clone())
                            .expect("history scope link"),
                    ),
                    ..ImportRunOptions::default()
                },
            )
            .await
            .expect("deleted-file replies import");
            assert!(replies.enumeration_complete, "{start}");
            server.await.expect("deleted-file replies server");
        }
        let status = db
            .store
            .load_import_scope_status(f.workspace_a, f.channel_a, &history_scope.scope_key, true)
            .await
            .expect("deleted-file status");
        assert!(status.scope_count >= 1, "{start}");
        assert_eq!(status.records_held, 0, "{start}");
        assert_eq!(status.uncertain, 0, "{start}");
        assert!(!status.source_limited, "{start}");
        assert!(status.enumeration_complete, "{start}");
        // The stored facts and the original judgement are unchanged.
        assert!(status.partial, "{start}");
        assert!(!status.page_integrity_complete, "{start}");
        assert_eq!(
            status.page_integrity_complete_allowing_deleted_files, deleted_only,
            "{start}"
        );
        assert_eq!(
            status.partial_allowing_deleted_files, !deleted_only,
            "{start}"
        );
        assert_eq!(
            status.deleted_file_pages,
            u64::from(deleted_only),
            "{start}"
        );
    }
}

/// A one-message page as the public collector parses it.  `pretty` changes
/// only the bytes, so the same content under another revision is a new source
/// page and gets its own event id.
fn parsed_file_event(
    mapping: &ImportMapping,
    revision: &str,
    at: &str,
    files: Value,
    pretty: bool,
) -> IngestEvent {
    let rows = json!([{"type": "message", "user": "U_SYN_A", "text": "synthetic stub body",
        "ts": at, "files": files}]);
    let bytes = if pretty {
        serde_json::to_vec_pretty(&rows)
    } else {
        serde_json::to_vec(&rows)
    }
    .expect("synthetic page");
    let batch = ImportParser::new(revision)
        .expect("parser revision")
        .parse(
            &bytes,
            mapping,
            SourceKind::History,
            ImportProvenance::new(
                "slack:conversations.history",
                "2026-11-25T00:00:00Z",
                SourceKind::History,
            )
            .expect("provenance"),
        )
        .expect("synthetic page parses");
    assert!(batch.held.is_empty());
    batch.events.into_iter().next().expect("one event")
}

async fn unresolved_reasons_of(owner: &PgPool, message_id: Uuid) -> Vec<(String, String)> {
    sqlx::query(
        "SELECT slack_file_id, reason FROM message_unresolved_files
         WHERE message_id = $1 ORDER BY slack_file_id",
    )
    .bind(message_id)
    .fetch_all(owner)
    .await
    .unwrap()
    .iter()
    .map(|row| {
        (
            row.try_get("slack_file_id").unwrap(),
            row.try_get("reason").unwrap(),
        )
    })
    .collect()
}

#[tokio::test]
#[ignore = "requires guarded disposable PostgreSQL owner/app roles; run serially"]
async fn a_file_not_found_stub_rereads_as_the_same_version_without_a_conflict() {
    let db = setup().await;
    let f = &db.fixture;
    let store = store_without_deletion(&db);
    let mapping = ImportMapping::single(f.workspace_a, f.channel_a, "T_SYN_A", "C_SYN_A")
        .expect("stub mapping");
    let current = archive_sources::PUBLIC_COLLECTOR_PARSER_REVISION;
    let v7 = archive_sources::PUBLIC_COLLECTOR_PARSER_REVISION_V7;
    let stub = |id: &str| {
        json!({"id": id, "created": 1700000510, "timestamp": 1700000510,
            "user": "U_SYN_A", "filetype": "", "file_access": "file_not_found"})
    };
    let tombstone = |id: &str| json!({"id": id, "mode": "tombstone"});
    let named =
        |id: &str| json!({"id": id, "name": "back.txt", "mimetype": "text/plain", "size": 4});

    // 1. The stub is stored as a deleted file; the same version read again
    //    after Slack tombstoned it is not a conflicting copy.
    let at = "1700000510.000001";
    assert_eq!(
        store
            .apply_event(parsed_file_event(
                &mapping,
                current,
                at,
                json!([stub("F_SYN_S1")]),
                false
            ))
            .await
            .unwrap(),
        ApplyOutcome::Applied
    );
    let row = message_row(&db.owner, f.workspace_a, at).await;
    assert_eq!(
        unresolved_reasons_of(&db.owner, row.id).await,
        [("F_SYN_S1".to_owned(), "deleted".to_owned())]
    );
    assert_eq!(
        store
            .apply_event(parsed_file_event(
                &mapping,
                current,
                at,
                json!([tombstone("F_SYN_S1")]),
                false
            ))
            .await
            .unwrap(),
        ApplyOutcome::Duplicate
    );
    assert_eq!(reconcile_jobs(&db.owner, row.id, "queued").await, 0);
    assert_eq!(
        body_and_state(&db.owner, f.workspace_a, at).await.1,
        "visible"
    );

    // 2. A stub stored as metadata_missing by v7 and read again by the current revision.
    let at = "1700000511.000001";
    assert_eq!(
        store
            .apply_event(parsed_file_event(
                &mapping,
                v7,
                at,
                json!([stub("F_SYN_S2")]),
                false
            ))
            .await
            .unwrap(),
        ApplyOutcome::Applied
    );
    let row = message_row(&db.owner, f.workspace_a, at).await;
    assert_eq!(
        unresolved_reasons_of(&db.owner, row.id).await,
        [("F_SYN_S2".to_owned(), "metadata_missing".to_owned())]
    );
    assert_eq!(
        store
            .apply_event(parsed_file_event(
                &mapping,
                current,
                at,
                json!([stub("F_SYN_S2")]),
                true
            ))
            .await
            .unwrap(),
        ApplyOutcome::Duplicate
    );
    assert_eq!(reconcile_jobs(&db.owner, row.id, "queued").await, 0);

    // 3. A file stored with its metadata that is later only a stub.
    let at = "1700000512.000001";
    assert_eq!(
        store
            .apply_event(parsed_file_event(
                &mapping,
                current,
                at,
                json!([named("F_SYN_S3")]),
                false
            ))
            .await
            .unwrap(),
        ApplyOutcome::Applied
    );
    assert_eq!(
        store
            .apply_event(parsed_file_event(
                &mapping,
                current,
                at,
                json!([stub("F_SYN_S3")]),
                false
            ))
            .await
            .unwrap(),
        ApplyOutcome::Duplicate
    );
    let row = message_row(&db.owner, f.workspace_a, at).await;
    assert_eq!(reconcile_jobs(&db.owner, row.id, "queued").await, 0);

    // 4. A stub that comes back with its metadata is not a deletion: the same
    //    version differs in a way that is not one, so it is a conflict.  The
    //    stored record stays and the new shape is kept beside it for review.
    let at = "1700000513.000001";
    assert_eq!(
        store
            .apply_event(parsed_file_event(
                &mapping,
                current,
                at,
                json!([stub("F_SYN_S4")]),
                false
            ))
            .await
            .unwrap(),
        ApplyOutcome::Applied
    );
    assert_eq!(
        store
            .apply_event(parsed_file_event(
                &mapping,
                current,
                at,
                json!([named("F_SYN_S4")]),
                false
            ))
            .await
            .unwrap(),
        ApplyOutcome::Uncertain
    );
    let row = message_row(&db.owner, f.workspace_a, at).await;
    assert_eq!(
        unresolved_reasons_of(&db.owner, row.id).await,
        [("F_SYN_S4".to_owned(), "deleted".to_owned())]
    );
    assert_eq!(
        body_and_state(&db.owner, f.workspace_a, at).await.1,
        "visible"
    );
    assert_eq!(reconcile_jobs(&db.owner, row.id, "queued").await, 1);
}

/// A page an earlier collector read and the current one reads again is the same
/// bytes.  The current revision must read it as new events, not as conflicting
/// copies of the older events' ids.
#[tokio::test]
#[ignore = "requires guarded disposable PostgreSQL owner/app roles; run serially"]
async fn the_same_page_read_by_a_newer_parser_revision_is_not_a_conflicting_event() {
    let db = setup().await;
    let f = &db.fixture;
    let store = store_without_deletion(&db);
    let mapping = ImportMapping::single(f.workspace_a, f.channel_a, "T_SYN_A", "C_SYN_A")
        .expect("reread mapping");
    let current = archive_sources::PUBLIC_COLLECTOR_PARSER_REVISION;
    let stub = json!([{"id": "F_SYN_R1", "created": 1700000520, "timestamp": 1700000520,
        "user": "U_SYN_A", "filetype": "", "file_access": "file_not_found"}]);
    let plain =
        json!([{"id": "F_SYN_R2", "name": "kept.txt", "mimetype": "text/plain", "size": 4}]);

    for (older, stored_reason, second) in [
        (
            archive_sources::PUBLIC_COLLECTOR_PARSER_REVISION_V7,
            "metadata_missing",
            520,
        ),
        (
            archive_sources::PUBLIC_COLLECTOR_PARSER_REVISION_V8,
            "deleted",
            530,
        ),
    ] {
        // A page with a stub.
        let at = format!("1700000{second}.000001");
        let first = parsed_file_event(&mapping, older, &at, stub.clone(), false);
        let again = parsed_file_event(&mapping, current, &at, stub.clone(), false);
        assert_ne!(first.event_id, again.event_id, "{older}");
        assert_eq!(
            store.apply_event(first).await.unwrap(),
            ApplyOutcome::Applied
        );
        assert_eq!(
            store.apply_event(again.clone()).await.unwrap(),
            ApplyOutcome::Duplicate,
            "{older}"
        );
        let row = message_row(&db.owner, f.workspace_a, &at).await;
        assert_eq!(reconcile_jobs(&db.owner, row.id, "queued").await, 0);
        assert_eq!(
            unresolved_reasons_of(&db.owner, row.id).await,
            [("F_SYN_R1".to_owned(), stored_reason.to_owned())]
        );
        assert_eq!(
            body_and_state(&db.owner, f.workspace_a, &at).await.1,
            "visible"
        );
        // The same bytes under the same revision are the same event.
        assert_eq!(
            store.apply_event(again).await.unwrap(),
            ApplyOutcome::Duplicate
        );

        // A page without any unresolved attachment.
        let at = format!("1700000{second}.000002");
        for (revision, outcome) in [
            (older, ApplyOutcome::Applied),
            (current, ApplyOutcome::Duplicate),
        ] {
            let event = parsed_file_event(&mapping, revision, &at, plain.clone(), false);
            assert_eq!(store.apply_event(event).await.unwrap(), outcome, "{older}");
        }
    }
}

/// Ordinal 163 of 2026-11-25 in one thread: the v7 turn left an observation
/// window incomplete, the v8 reissue read the same bytes and met the v7 payloads
/// under the same event ids, and the next reissue reads the same bytes with the
/// current revision.  It must neither conflict with the v7 events nor with the
/// v8 page receipts, and its window must complete.
#[tokio::test]
#[ignore = "requires guarded disposable PostgreSQL owner/app roles; run serially"]
async fn a_reissued_window_completes_after_older_revisions_read_the_same_pages() {
    let db = setup().await;
    let f = &db.fixture;
    let team_id = "T_SYN_A";
    let channel_id = "C_SYN_A";
    let mapping = ImportMapping::single(f.workspace_a, f.channel_a, team_id, channel_id)
        .expect("reissue mapping");
    let start = 1_700_008_000_i64;
    let oldest = ts(&format!("{start}.000000"));
    let latest = ts(&format!("{}.000000", start + 2));
    let root_ts = format!("{}.000001", start + 1);
    let parent = json!({
        "type": "message", "team": team_id, "channel": channel_id,
        "user": "U_SYN_A", "text": "synthetic stub parent", "ts": root_ts,
        "thread_ts": root_ts, "reply_count": 1,
        "files": [{"id": "F_SYN_REISSUE", "created": start, "timestamp": start,
                   "user": "U_SYN_A", "filetype": "", "file_access": "file_not_found"}]
    });
    let reply = json!({
        "type": "message", "team": team_id, "channel": channel_id,
        "user": "U_SYN_A", "text": "synthetic reply",
        "ts": format!("{}.000002", start + 1), "thread_ts": root_ts
    });
    // Production runs with deletion disabled.
    let production_store = store_without_deletion(&db);
    let mut statuses = Vec::new();
    for (label, revision) in [
        ("v7", archive_sources::PUBLIC_COLLECTOR_PARSER_REVISION_V7),
        ("v8", archive_sources::PUBLIC_COLLECTOR_PARSER_REVISION_V8),
        ("current", archive_sources::PUBLIC_COLLECTOR_PARSER_REVISION),
    ] {
        let parser = ImportParser::new(revision).expect("parser");
        let history_scope = ImportScope::new(
            format!("synthetic:reissue:history:{label}"),
            team_id,
            channel_id,
            "history",
            Some(oldest.clone()),
            Some(latest.clone()),
            None,
        )
        .expect("reissue history scope");
        let replies_scope = ImportScope::new(
            format!("synthetic:reissue:replies:{label}"),
            team_id,
            channel_id,
            "replies",
            Some(oldest.clone()),
            Some(latest.clone()),
            Some(ts(&root_ts)),
        )
        .expect("reissue replies scope");
        for (scope, response, request_kind, scope_link) in [
            (
                &history_scope,
                slack_page_response(vec![parent.clone()], None, false),
                SourceRequestKind::History {
                    oldest: Some(oldest.clone()),
                    latest: Some(latest.clone()),
                    inclusive: false,
                },
                None,
            ),
            (
                &replies_scope,
                slack_replies_response(vec![parent.clone(), reply.clone()], None),
                SourceRequestKind::Replies {
                    thread_ts: ts(&root_ts),
                    oldest: Some(oldest.clone()),
                    latest: Some(latest.clone()),
                    inclusive: false,
                },
                Some(ImportScopeLink::new(history_scope.scope_key.clone()).expect("reissue link")),
            ),
        ] {
            let (base_url, server) = http_mock_server(vec![
                slack_auth_response(team_id, "synthetic-workspace"),
                slack_info_response(team_id, channel_id),
                response,
            ])
            .await;
            let mut source = mock_source(&base_url, team_id, channel_id);
            source.probe().await.expect("reissue preflight");
            let mut store = PgImportStore(production_store.clone());
            let run = run_import(
                &mut source,
                &mut store,
                &parser,
                &mapping,
                SourceKind::History,
                ImportProvenance::new(
                    "slack:conversations.history",
                    "2026-11-25T00:00:00Z",
                    SourceKind::History,
                )
                .expect("provenance"),
                scope.scope_key.clone(),
                ImportRunOptions {
                    request_kind,
                    scope: Some(scope.clone()),
                    scope_link,
                    ..ImportRunOptions::default()
                },
            )
            .await
            .unwrap_or_else(|error| panic!("{label} {} import: {error:?}", scope.request_kind));
            assert!(run.enumeration_complete, "{label}");
            server.await.expect("reissue server");
        }
        statuses.push(
            production_store
                .load_import_scope_status(
                    f.workspace_a,
                    f.channel_a,
                    &history_scope.scope_key,
                    true,
                )
                .await
                .expect("reissue status"),
        );
    }
    // v7: the stub is metadata_missing, so the pages are not only deleted files.
    assert_eq!(statuses[0].uncertain, 0);
    assert!(!statuses[0].page_integrity_complete_allowing_deleted_files);
    // v8: the same event ids carry another payload.
    assert!(statuses[1].uncertain > 0);
    assert!(!statuses[1].page_integrity_complete_allowing_deleted_files);
    // The current revision completes the window.
    assert_eq!(statuses[2].uncertain, 0);
    assert_eq!(statuses[2].records_held, 0);
    assert!(statuses[2].page_integrity_complete_allowing_deleted_files);
    assert!(!statuses[2].partial_allowing_deleted_files);
    assert_eq!(statuses[2].deleted_file_pages, 2);
    // One message each, however many revisions read it.
    let messages = sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM messages
         WHERE workspace_id = $1 AND source_ts IN ($2, $3)",
    )
    .bind(f.workspace_a)
    .bind(&root_ts)
    .bind(format!("{}.000002", start + 1))
    .fetch_one(&db.owner)
    .await
    .unwrap();
    assert_eq!(messages, 2);
    let row = message_row(&db.owner, f.workspace_a, &root_ts).await;
    assert_eq!(
        unresolved_reasons_of(&db.owner, row.id).await,
        [("F_SYN_REISSUE".to_owned(), "metadata_missing".to_owned())]
    );
}

// --- Deletion disabled outside D0 (operator decision 2026-11-09) -----------

/// The production behavior: the same app connection with deletion disabled.
#[derive(Debug, PartialEq, Eq)]
struct DbFile {
    name: String,
    mime_type: Option<String>,
    size: Option<i64>,
    object_ref: Option<String>,
    state: String,
}

async fn file_row(owner: &PgPool, workspace_id: Uuid, slack_file_id: &str) -> DbFile {
    let row = sqlx::query(
        "SELECT name, mime_type, size_bytes, object_ref, state
         FROM files WHERE workspace_id = $1 AND slack_file_id = $2",
    )
    .bind(workspace_id)
    .bind(slack_file_id)
    .fetch_one(owner)
    .await
    .expect("synthetic file row");
    DbFile {
        name: row.try_get("name").unwrap(),
        mime_type: row.try_get("mime_type").unwrap(),
        size: row.try_get("size_bytes").unwrap(),
        object_ref: row.try_get("object_ref").unwrap(),
        state: row.try_get("state").unwrap(),
    }
}

/// Slack replaces an attachment's content, such as a canvas, without a new
/// message version.  With deletion disabled a collector re-read takes the new
/// metadata into `files`, keeps the stored object, and never conflicts.
#[tokio::test]
#[ignore = "requires guarded disposable PostgreSQL owner/app roles; run serially"]
async fn a_replaced_attachment_updates_its_metadata_and_keeps_the_stored_object() {
    let db = setup().await;
    let f = &db.fixture;
    let store = store_without_deletion(&db);
    let mapping = ImportMapping::single(f.workspace_a, f.channel_a, "T_SYN_A", "C_SYN_A")
        .expect("replaced file mapping");
    let current = archive_sources::PUBLIC_COLLECTOR_PARSER_REVISION;
    let canvas = |name: &str, size: i64| {
        json!({"id": "F_SYN_R1", "name": name, "mimetype": "application/vnd.slack-docs",
            "size": size})
    };
    let text_file = || {
        json!({"id": "F_SYN_R2", "name": "synthetic.txt", "mimetype": "text/plain",
            "size": 3})
    };
    // Every read is new bytes, so each is a new event rather than a replay.
    let mut reads = 0_u32;
    let mut read = |at: &str, files: Vec<Value>| {
        reads += 1;
        let mut event = parsed_file_event(&mapping, current, at, Value::Array(files), false);
        event.event_id = format!("synthetic-replaced-{reads}");
        event
    };
    let at = "1700000601.000001";
    let first = read(at, vec![canvas("synthetic canvas", 10), text_file()]);
    assert_eq!(
        store.apply_event(first).await.unwrap(),
        ApplyOutcome::Applied
    );
    let message = message_row(&db.owner, f.workspace_a, at).await;

    // The attachment import has published a stored object.
    let object_ref = "dddddddd-dddd-4ddd-8ddd-dddddddddddf";
    sqlx::query(
        "UPDATE files SET object_ref = $2, checksum = decode(repeat('ab', 32), 'hex'),
                crypto_format = 'age-v1', key_version = 'd0-age-x25519-v1', state = 'ready'
         WHERE workspace_id = $1 AND slack_file_id = 'F_SYN_R1'",
    )
    .bind(f.workspace_a)
    .bind(object_ref)
    .execute(&db.owner)
    .await
    .unwrap();
    let published = |name: &str, size: i64| DbFile {
        name: name.to_owned(),
        mime_type: Some("application/vnd.slack-docs".to_owned()),
        size: Some(size),
        object_ref: Some(object_ref.to_owned()),
        state: "ready".to_owned(),
    };

    // The size changes, comes back to the first read's value, and changes
    // again together with the name.
    for (name, size) in [
        ("synthetic canvas", 20),
        ("synthetic canvas", 10),
        ("synthetic renamed", 30),
    ] {
        let again = read(at, vec![canvas(name, size), text_file()]);
        assert_eq!(
            store.apply_event(again).await.unwrap(),
            ApplyOutcome::Duplicate,
            "{name} {size}"
        );
        assert_eq!(
            file_row(&db.owner, f.workspace_a, "F_SYN_R1").await,
            published(name, size)
        );
    }
    // A value the read does not carry keeps the stored one.
    let sparse = read(
        at,
        vec![
            json!({"id": "F_SYN_R1", "name": "synthetic renamed"}),
            text_file(),
        ],
    );
    assert_eq!(
        store.apply_event(sparse).await.unwrap(),
        ApplyOutcome::Duplicate
    );
    assert_eq!(
        file_row(&db.owner, f.workspace_a, "F_SYN_R1").await,
        published("synthetic renamed", 30)
    );
    // Beside a deleted attachment, which stays as stored.
    let beside = read(
        at,
        vec![
            canvas("synthetic renamed", 40),
            json!({"id": "F_SYN_R2", "mode": "tombstone"}),
        ],
    );
    assert_eq!(
        store.apply_event(beside).await.unwrap(),
        ApplyOutcome::Duplicate
    );
    assert_eq!(
        file_row(&db.owner, f.workspace_a, "F_SYN_R1").await,
        published("synthetic renamed", 40)
    );
    assert_eq!(
        file_row(&db.owner, f.workspace_a, "F_SYN_R2").await.size,
        Some(3)
    );
    assert_eq!(reconcile_jobs(&db.owner, message.id, "queued").await, 0);
    assert_eq!(
        message_row(&db.owner, f.workspace_a, at).await.content_hash,
        message.content_hash
    );
    for table in ["file_object_retirements", "file_object_uuid_registry"] {
        let rows: i64 = sqlx::query_scalar(&format!("SELECT count(*) FROM {table}"))
            .fetch_one(&db.owner)
            .await
            .unwrap();
        assert_eq!(rows, 0, "{table}");
    }

    // An import never replaces stored metadata.
    let mut imported = read(at, vec![canvas("synthetic canvas", 10), text_file()]);
    imported.source_kind = SourceKind::Import;
    assert_eq!(
        store.apply_event(imported).await.unwrap(),
        ApplyOutcome::Duplicate,
        "the first read's content"
    );
    let mut imported = read(at, vec![canvas("synthetic renamed", 50), text_file()]);
    imported.source_kind = SourceKind::Import;
    assert_eq!(
        store.apply_event(imported).await.unwrap(),
        ApplyOutcome::Uncertain
    );
    // Another body, or another attachment, is still a conflict.
    let mut reworded = read(at, vec![canvas("synthetic renamed", 60), text_file()]);
    if let Change::Upsert { text, .. } = &mut reworded.change {
        text.push_str(" reworded");
    }
    assert_eq!(
        store.apply_event(reworded).await.unwrap(),
        ApplyOutcome::Uncertain
    );
    let added = read(
        at,
        vec![
            canvas("synthetic renamed", 60),
            text_file(),
            json!({"id": "F_SYN_R3", "name": "new.txt", "size": 1}),
        ],
    );
    assert_eq!(
        store.apply_event(added).await.unwrap(),
        ApplyOutcome::Uncertain
    );
    assert_eq!(
        file_row(&db.owner, f.workspace_a, "F_SYN_R1").await,
        published("synthetic renamed", 40)
    );

    // A file shared by two messages: once one re-read has moved its metadata,
    // the other message's re-read is not a conflict either.
    let shared = |size: i64| json!({"id": "F_SYN_R4", "name": "shared.txt", "size": size});
    let (one, two) = ("1700000602.000001", "1700000603.000001");
    for at in [one, two] {
        let event = read(at, vec![shared(5)]);
        assert_eq!(
            store.apply_event(event).await.unwrap(),
            ApplyOutcome::Applied
        );
    }
    for at in [two, one] {
        let event = read(at, vec![shared(6)]);
        assert_eq!(
            store.apply_event(event).await.unwrap(),
            ApplyOutcome::Duplicate,
            "{at}"
        );
    }
    assert_eq!(
        file_row(&db.owner, f.workspace_a, "F_SYN_R4").await.size,
        Some(6)
    );
    let row = message_row(&db.owner, f.workspace_a, one).await;
    assert_eq!(reconcile_jobs(&db.owner, row.id, "queued").await, 0);

    // With deletion enforced a same-version difference stays a conflict.
    let enforced = read(two, vec![shared(7)]);
    assert_eq!(
        db.store.apply_event(enforced).await.unwrap(),
        ApplyOutcome::Uncertain
    );
}

/// A newer version of a message with deletion disabled never retires a stored
/// object: no deletion work is queued and its reference is not fenced.  A
/// rename keeps it published; a new size returns the row to `pending`.
#[tokio::test]
#[ignore = "requires guarded disposable PostgreSQL owner/app roles; run serially"]
async fn a_newer_version_with_deletion_disabled_retires_no_stored_object() {
    let db = setup().await;
    let f = &db.fixture;
    let store = store_without_deletion(&db);
    let at = "1700000611.000001";
    let version = |number: u32, name: &str, size: i64| {
        let mut change = upsert(
            "synthetic body",
            "U_SYN_A",
            None,
            vec![FileInput {
                slack_file_id: "F_SYN_V1".to_owned(),
                name: name.to_owned(),
                mime_type: Some("text/plain".to_owned()),
                size: Some(size),
            }],
        );
        if let Change::Upsert { text, .. } = &mut change {
            text.push_str(&number.to_string());
        }
        event(
            f.workspace_a,
            &format!("synthetic-newer-{number}"),
            "T_SYN_A",
            "C_SYN_A",
            at,
            &format!("1700000611.{number:06}"),
            SourceKind::History,
            change,
        )
    };
    assert_eq!(
        store
            .apply_event(version(1, "first.txt", 10))
            .await
            .unwrap(),
        ApplyOutcome::Applied
    );
    let object_ref = "eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeef";
    sqlx::query(
        "UPDATE files SET object_ref = $2, checksum = decode(repeat('cd', 32), 'hex'),
                crypto_format = 'age-v1', key_version = 'd0-age-x25519-v1', state = 'ready'
         WHERE workspace_id = $1 AND slack_file_id = 'F_SYN_V1'",
    )
    .bind(f.workspace_a)
    .bind(object_ref)
    .execute(&db.owner)
    .await
    .unwrap();
    let fenced = || async {
        sqlx::query_as::<_, (i64, i64)>(
            "SELECT (SELECT count(*) FROM file_object_retirements),
                    (SELECT count(*) FROM file_object_uuid_registry)",
        )
        .fetch_one(&db.owner)
        .await
        .unwrap()
    };

    assert_eq!(
        store
            .apply_event(version(2, "renamed.txt", 10))
            .await
            .unwrap(),
        ApplyOutcome::Applied
    );
    assert_eq!(
        file_row(&db.owner, f.workspace_a, "F_SYN_V1").await,
        DbFile {
            name: "renamed.txt".to_owned(),
            mime_type: Some("text/plain".to_owned()),
            size: Some(10),
            object_ref: Some(object_ref.to_owned()),
            state: "ready".to_owned(),
        }
    );
    assert_eq!(fenced().await, (0, 0));

    assert_eq!(
        store
            .apply_event(version(3, "renamed.txt", 20))
            .await
            .unwrap(),
        ApplyOutcome::Applied
    );
    assert_eq!(
        file_row(&db.owner, f.workspace_a, "F_SYN_V1").await,
        DbFile {
            name: "renamed.txt".to_owned(),
            mime_type: Some("text/plain".to_owned()),
            size: Some(20),
            object_ref: None,
            state: "pending".to_owned(),
        }
    );
    assert_eq!(fenced().await, (0, 0));
}

fn store_without_deletion(db: &TestDb) -> PgStore {
    PgStore::new(db.store.pool().clone(), CURSOR_KEY.to_vec())
        .expect("cursor key")
        .with_deletion_enforced(false)
}

async fn body_and_state(
    owner: &PgPool,
    workspace_id: Uuid,
    source_ts: &str,
) -> (Option<String>, String, Option<String>) {
    let row = sqlx::query(
        "SELECT body_text, state, subtype FROM messages WHERE workspace_id = $1 AND source_ts = $2",
    )
    .bind(workspace_id)
    .bind(source_ts)
    .fetch_one(owner)
    .await
    .expect("synthetic message row");
    (
        row.try_get("body_text").unwrap(),
        row.try_get("state").unwrap(),
        row.try_get("subtype").unwrap(),
    )
}

async fn kept_variants(owner: &PgPool, message_id: Uuid, body: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM message_revisions WHERE message_id = $1 AND body_text = $2",
    )
    .bind(message_id)
    .bind(body)
    .fetch_one(owner)
    .await
    .unwrap()
}

async fn reconcile_jobs(owner: &PgPool, message_id: Uuid, state: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM jobs WHERE job_type = 'reconcile_message' AND message_id = $1 AND state = $2",
    )
    .bind(message_id)
    .bind(state)
    .fetch_one(owner)
    .await
    .unwrap()
}

fn deleted_parent_placeholder() -> Change {
    Change::Upsert {
        text: "This message was deleted.".to_owned(),
        author_id: "USLACKBOT".to_owned(),
        thread_ts: None,
        subtype: Some("tombstone".to_owned()),
        files: Vec::new(),
        unresolved_files: Vec::new(),
    }
}

#[tokio::test]
#[ignore = "requires guarded disposable PostgreSQL owner/app roles; run serially"]
async fn same_version_conflict_keeps_the_stored_body_when_deletion_is_disabled() {
    let db = setup().await;
    let f = &db.fixture;
    let store = store_without_deletion(&db);
    assert!(!store.deletion_enforced());
    let at = "1700000131.000001";
    let first = event(
        f.workspace_a,
        "kept-conflict-a",
        "T_SYN_A",
        "C_SYN_A",
        at,
        at,
        SourceKind::History,
        upsert("kept body A", "U_SYN_A", None, Vec::new()),
    );
    let second = event(
        f.workspace_a,
        "kept-conflict-b",
        "T_SYN_A",
        "C_SYN_A",
        at,
        at,
        SourceKind::History,
        upsert("kept body B", "U_SYN_A", None, Vec::new()),
    );
    assert_eq!(
        store.apply_event(first).await.unwrap(),
        ApplyOutcome::Applied
    );
    assert_eq!(
        store.apply_event(second.clone()).await.unwrap(),
        ApplyOutcome::Uncertain
    );
    let (body, state, _) = body_and_state(&db.owner, f.workspace_a, at).await;
    assert_eq!(body.as_deref(), Some("kept body A"));
    assert_eq!(state, "visible");
    let row = message_row(&db.owner, f.workspace_a, at).await;
    assert!(
        store
            .message(&db.auth_a, f.workspace_a, row.id)
            .await
            .is_ok()
    );
    // The conflicting copy is kept beside the stored body, once.
    assert_eq!(kept_variants(&db.owner, row.id, "kept body B").await, 1);
    assert_eq!(reconcile_jobs(&db.owner, row.id, "queued").await, 1);
    assert_eq!(
        store.apply_event(second).await.unwrap(),
        ApplyOutcome::Duplicate
    );
    assert_eq!(kept_variants(&db.owner, row.id, "kept body B").await, 1);
}

#[tokio::test]
#[ignore = "requires guarded disposable PostgreSQL owner/app roles; run serially"]
async fn deleted_parent_placeholder_never_replaces_a_stored_message() {
    let db = setup().await;
    let f = &db.fixture;
    for (label, store, at, newer) in [
        (
            "enforced",
            db.store.clone().with_deletion_enforced(true),
            "1700000132.000001",
            "1700000132.000002",
        ),
        (
            "disabled",
            store_without_deletion(&db),
            "1700000133.000001",
            "1700000133.000002",
        ),
    ] {
        let parent = event(
            f.workspace_a,
            &format!("{label}-parent"),
            "T_SYN_A",
            "C_SYN_A",
            at,
            at,
            SourceKind::History,
            upsert("kept parent body", "U_SYN_A", None, Vec::new()),
        );
        assert_eq!(
            store.apply_event(parent).await.unwrap(),
            ApplyOutcome::Applied,
            "{label}"
        );
        for (suffix, version) in [("same", at), ("newer", newer)] {
            let placeholder = event(
                f.workspace_a,
                &format!("{label}-placeholder-{suffix}"),
                "T_SYN_A",
                "C_SYN_A",
                at,
                version,
                SourceKind::History,
                deleted_parent_placeholder(),
            );
            assert_eq!(
                store.apply_event(placeholder).await.unwrap(),
                ApplyOutcome::Duplicate,
                "{label} {suffix}"
            );
            let (body, state, subtype) = body_and_state(&db.owner, f.workspace_a, at).await;
            assert_eq!(
                body.as_deref(),
                Some("kept parent body"),
                "{label} {suffix}"
            );
            assert_eq!(state, "visible", "{label} {suffix}");
            assert_eq!(subtype, None, "{label} {suffix}");
        }
        let row = message_row(&db.owner, f.workspace_a, at).await;
        assert_eq!(
            kept_variants(&db.owner, row.id, "This message was deleted.").await,
            2,
            "{label}"
        );
    }
    // A placeholder for a parent the archive never held is stored as itself.
    let fresh = "1700000134.000001";
    let placeholder = event(
        f.workspace_a,
        "fresh-placeholder",
        "T_SYN_A",
        "C_SYN_A",
        fresh,
        fresh,
        SourceKind::History,
        deleted_parent_placeholder(),
    );
    assert_eq!(
        store_without_deletion(&db)
            .apply_event(placeholder)
            .await
            .unwrap(),
        ApplyOutcome::Applied
    );
    let (body, state, subtype) = body_and_state(&db.owner, f.workspace_a, fresh).await;
    assert_eq!(body.as_deref(), Some("This message was deleted."));
    assert_eq!(state, "visible");
    assert_eq!(subtype.as_deref(), Some("tombstone"));
}

#[tokio::test]
#[ignore = "requires guarded disposable PostgreSQL owner/app roles; run serially"]
async fn deletion_is_recorded_without_blanking_or_purging_when_disabled() {
    let db = setup().await;
    let f = &db.fixture;
    let store = store_without_deletion(&db);
    let at = "1700000135.000001";
    let original = event(
        f.workspace_a,
        "kept-before-delete",
        "T_SYN_A",
        "C_SYN_A",
        at,
        at,
        SourceKind::Event,
        upsert("kept after deletion", "U_SYN_A", None, Vec::new()),
    );
    assert_eq!(
        store.apply_event(original).await.unwrap(),
        ApplyOutcome::Applied
    );
    let deletion = event(
        f.workspace_a,
        "recorded-delete",
        "T_SYN_A",
        "C_SYN_A",
        at,
        "1700000136.000001",
        SourceKind::Event,
        Change::Delete,
    );
    assert_eq!(
        store.apply_event(deletion).await.unwrap(),
        ApplyOutcome::Applied
    );
    let (body, state, _) = body_and_state(&db.owner, f.workspace_a, at).await;
    assert_eq!(body.as_deref(), Some("kept after deletion"));
    assert_eq!(state, "visible");
    let row = message_row(&db.owner, f.workspace_a, at).await;
    let purge_jobs: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM jobs WHERE job_type = 'purge_message' AND message_id = $1",
    )
    .bind(row.id)
    .fetch_one(&db.owner)
    .await
    .unwrap();
    assert_eq!(purge_jobs, 0);
    let tombstone = sqlx::query(
        "SELECT purge_state, purge_error_code FROM deletion_tombstones WHERE source_ts = $1",
    )
    .bind(at)
    .fetch_one(&db.owner)
    .await
    .unwrap();
    assert_eq!(
        tombstone.try_get::<String, _>("purge_state").unwrap(),
        "blocked"
    );
    assert_eq!(
        tombstone
            .try_get::<Option<String>, _>("purge_error_code")
            .unwrap()
            .as_deref(),
        Some("deletion_disabled")
    );
    let inbox_payloads_purged: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM event_inbox WHERE event_id = 'recorded-delete' AND payload ? 'purged'")
        .fetch_one(&db.owner).await.unwrap();
    assert_eq!(inbox_payloads_purged, 0);
    // A recorded deletion does not fence what the source still provides.
    let later = event(
        f.workspace_a,
        "kept-after-delete-edit",
        "T_SYN_A",
        "C_SYN_A",
        at,
        "1700000137.000001",
        SourceKind::Event,
        upsert("kept edit", "U_SYN_A", None, Vec::new()),
    );
    assert_eq!(
        store.apply_event(later).await.unwrap(),
        ApplyOutcome::Applied
    );
    assert_eq!(
        kept_variants(&db.owner, row.id, "kept after deletion").await,
        1
    );
    assert_eq!(
        store.purge_message(Uuid::new_v4(), Uuid::new_v4()).await,
        Err(ArchiveError::InvalidInput("deletion_disabled"))
    );
}

/// The links of one synthetic file: those shown with a message, and those an
/// edit removed.
async fn attachment_link_counts(db: &TestDb, slack_file_id: &str) -> (i64, i64) {
    sqlx::query_as(
        "SELECT (SELECT count(*) FROM message_files l JOIN files f ON f.id = l.file_id
                 WHERE f.workspace_id = $1 AND f.slack_file_id = $2),
                (SELECT count(*) FROM message_detached_files l JOIN files f ON f.id = l.file_id
                 WHERE f.workspace_id = $1 AND f.slack_file_id = $2)",
    )
    .bind(db.fixture.workspace_a)
    .bind(slack_file_id)
    .fetch_one(&db.owner)
    .await
    .unwrap()
}

fn kept_file() -> FileInput {
    FileInput {
        slack_file_id: "F_SYN_KEPT".to_owned(),
        name: "kept.txt".to_owned(),
        mime_type: Some("text/plain".to_owned()),
        size: Some(4),
    }
}

#[tokio::test]
#[ignore = "requires guarded disposable PostgreSQL owner/app roles; run serially"]
async fn edit_detaches_a_removed_attachment_when_deletion_is_disabled() {
    let db = setup().await;
    let f = &db.fixture;
    let store = store_without_deletion(&db);
    let at = "1700000138.000001";
    let version = |name: &str, version: &str, files: Vec<FileInput>| {
        event(
            f.workspace_a,
            name,
            "T_SYN_A",
            "C_SYN_A",
            at,
            version,
            SourceKind::Event,
            upsert(name, "U_SYN_A", None, files),
        )
    };
    assert_eq!(
        store
            .apply_event(version("kept-file-original", at, vec![kept_file()]))
            .await
            .unwrap(),
        ApplyOutcome::Applied
    );
    let message_id = message_row(&db.owner, f.workspace_a, at).await.id;
    let file_id = store
        .message(&db.auth_a, f.workspace_a, message_id)
        .await
        .unwrap()
        .files[0]
        .id;
    assert_eq!(
        store
            .apply_event(version("kept-file-edit", "1700000139.000001", Vec::new()))
            .await
            .unwrap(),
        ApplyOutcome::Applied
    );
    let kept = sqlx::query(
        "SELECT f.state, f.name,
                (SELECT d.detached_version_micros FROM message_detached_files d
                 WHERE d.message_id = $2 AND d.file_id = f.id) AS detached_version,
                (SELECT count(*) FROM jobs j WHERE j.job_type = 'file_download'
                   AND j.payload->>'file_id' = f.id::text AND j.state = 'cancelled') AS cancelled
         FROM files f WHERE f.id = $1",
    )
    .bind(file_id)
    .bind(message_id)
    .fetch_one(&db.owner)
    .await
    .unwrap();
    assert_eq!(kept.try_get::<String, _>("state").unwrap(), "pending");
    assert_eq!(kept.try_get::<String, _>("name").unwrap(), "kept.txt");
    assert_eq!(
        kept.try_get::<i64, _>("detached_version").unwrap(),
        1_700_000_139_000_001
    );
    assert_eq!(kept.try_get::<i64, _>("cancelled").unwrap(), 0);
    assert_eq!(attachment_link_counts(&db, "F_SYN_KEPT").await, (0, 1));
    // The Web neither lists nor serves the removed attachment.
    let message = store
        .message(&db.auth_a, f.workspace_a, message_id)
        .await
        .unwrap();
    assert!(message.files.is_empty() && message.unresolved_files.is_empty());
    assert_eq!(
        store
            .file_metadata(&db.auth_a, f.workspace_a, file_id)
            .await
            .unwrap_err(),
        ArchiveError::NotFound
    );
    // A later version that lists the file again shows it again.
    assert_eq!(
        store
            .apply_event(version(
                "kept-file-restored",
                "1700000140.500001",
                vec![kept_file()]
            ))
            .await
            .unwrap(),
        ApplyOutcome::Applied
    );
    assert_eq!(attachment_link_counts(&db, "F_SYN_KEPT").await, (1, 0));
    assert_eq!(
        store
            .message(&db.auth_a, f.workspace_a, message_id)
            .await
            .unwrap()
            .files[0]
            .id,
        file_id
    );
}

/// The purge of a deleted message (deletion enforced, D0 only) also removes
/// the attachments an earlier edit detached from it.
#[tokio::test]
#[ignore = "requires guarded disposable PostgreSQL owner/app roles; run serially"]
async fn purge_includes_detached_attachments() {
    let db = setup().await;
    let f = &db.fixture;
    let at = "1700000146.000001";
    let version = |name: &str, version: &str, change: Change| {
        event(
            f.workspace_a,
            name,
            "T_SYN_A",
            "C_SYN_A",
            at,
            version,
            SourceKind::Event,
            change,
        )
    };
    let without_deletion = store_without_deletion(&db);
    for item in [
        version(
            "detached-purge-original",
            at,
            upsert("with file", "U_SYN_A", None, vec![kept_file()]),
        ),
        version(
            "detached-purge-edit",
            "1700000147.000001",
            upsert("without file", "U_SYN_A", None, Vec::new()),
        ),
    ] {
        assert_eq!(
            without_deletion.apply_event(item).await.unwrap(),
            ApplyOutcome::Applied
        );
    }
    assert_eq!(attachment_link_counts(&db, "F_SYN_KEPT").await, (0, 1));
    let enforced = db.store.clone().with_deletion_enforced(true);
    assert_eq!(
        enforced
            .apply_event(version(
                "detached-purge-delete",
                "1700000148.000001",
                Change::Delete
            ))
            .await
            .unwrap(),
        ApplyOutcome::Applied
    );
    let lease = enforced
        .claim_job(
            "synthetic-detached-purge",
            &["purge_message".into()],
            Duration::seconds(30),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        enforced
            .purge_message(lease.id, lease.lease_token)
            .await
            .unwrap()
            .unwrap()
            .status,
        PurgeStatus::Completed
    );
    assert_eq!(attachment_link_counts(&db, "F_SYN_KEPT").await, (0, 0));
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM files WHERE workspace_id = $1 AND slack_file_id = 'F_SYN_KEPT'",
        )
        .bind(f.workspace_a)
        .fetch_one(&db.owner)
        .await
        .unwrap(),
        0
    );
}

/// What the Web reads: an attachment the edited copy no longer serves stays
/// listed as an attachment, and is not listed a second time as unresolved.
#[tokio::test]
#[ignore = "requires guarded disposable PostgreSQL owner/app roles; run serially"]
async fn a_kept_attachment_is_not_listed_again_as_unresolved() {
    let db = setup().await;
    let f = &db.fixture;
    let store = store_without_deletion(&db);
    let at = "1700000144.000001";
    let file = FileInput {
        slack_file_id: "F_SYN_SHOWN".to_owned(),
        name: "shown.txt".to_owned(),
        mime_type: Some("text/plain".to_owned()),
        size: Some(5),
    };
    let original = event(
        f.workspace_a,
        "shown-file-original",
        "T_SYN_A",
        "C_SYN_A",
        at,
        at,
        SourceKind::Event,
        upsert("with file", "U_SYN_A", None, vec![file]),
    );
    assert_eq!(
        store.apply_event(original).await.unwrap(),
        ApplyOutcome::Applied
    );
    let mut change = upsert("edited", "U_SYN_A", None, Vec::new());
    let Change::Upsert {
        unresolved_files, ..
    } = &mut change
    else {
        unreachable!()
    };
    for (attachment_index, slack_file_id) in ["F_SYN_SHOWN", "F_SYN_NEVER"].into_iter().enumerate()
    {
        unresolved_files.push(UnresolvedFileInput {
            slack_file_id: slack_file_id.to_owned(),
            name: None,
            mime_type: None,
            size: None,
            reason: UnresolvedFileReason::Tombstoned,
            lineage: AttachmentLineage {
                source_file_sha256: "d".repeat(64),
                record_index: 0,
                attachment_index: attachment_index as u64,
                parser_revision: "slack-standard-offline-v9".into(),
            },
        });
    }
    let edit = event(
        f.workspace_a,
        "shown-file-edit",
        "T_SYN_A",
        "C_SYN_A",
        at,
        "1700000145.000001",
        SourceKind::Event,
        change,
    );
    assert_eq!(
        store.apply_event(edit).await.unwrap(),
        ApplyOutcome::Applied
    );
    let message_id = message_row(&db.owner, f.workspace_a, at).await.id;
    let message = store
        .message(&db.auth_a, f.workspace_a, message_id)
        .await
        .unwrap();
    assert_eq!(message.body.text, "edited");
    assert_eq!(
        message
            .files
            .iter()
            .map(|file| file.name.as_str())
            .collect::<Vec<_>>(),
        ["shown.txt"]
    );
    assert_eq!(
        message
            .unresolved_files
            .iter()
            .map(|file| file.slack_file_id.as_str())
            .collect::<Vec<_>>(),
        ["F_SYN_NEVER"]
    );
}

#[tokio::test]
#[ignore = "requires guarded disposable PostgreSQL owner/app roles; run serially"]
async fn blanked_message_is_restored_only_from_a_matching_source() {
    let db = setup().await;
    let f = &db.fixture;
    let at = "1700000140.000001";
    let original = event(
        f.workspace_a,
        "blank-original",
        "T_SYN_A",
        "C_SYN_A",
        at,
        at,
        SourceKind::Import,
        upsert("original body", "U_SYN_A", None, Vec::new()),
    );
    let conflicting = event(
        f.workspace_a,
        "blank-conflict",
        "T_SYN_A",
        "C_SYN_A",
        at,
        at,
        SourceKind::History,
        upsert("conflicting body", "U_SYN_A", None, Vec::new()),
    );
    // Reproduce the pre-2026-11-09 blanking with the D0 (deletion enforced) store.
    let enforced = db.store.clone().with_deletion_enforced(true);
    assert_eq!(
        enforced.apply_event(original.clone()).await.unwrap(),
        ApplyOutcome::Applied
    );
    assert_eq!(
        enforced.apply_event(conflicting.clone()).await.unwrap(),
        ApplyOutcome::Uncertain
    );
    let row = message_row(&db.owner, f.workspace_a, at).await;
    assert_eq!(body_and_state(&db.owner, f.workspace_a, at).await.0, None);

    let store = store_without_deletion(&db);
    let blanked = store.list_blanked_messages().await.unwrap();
    let listed = blanked
        .iter()
        .find(|m| m.message_id == row.id)
        .expect("listed");
    assert_eq!(listed.source_ts.as_str(), at);
    assert_eq!(listed.source_channel_id, "C_SYN_A");

    assert_eq!(
        store
            .restore_blanked_message(row.id, &conflicting, true)
            .await
            .unwrap(),
        archive_adapters::BlankedRestoreOutcome::SourceMismatch
    );
    let mut other_version = original.clone();
    other_version.source_version = ts("1700000141.000001");
    assert_eq!(
        store
            .restore_blanked_message(row.id, &other_version, true)
            .await
            .unwrap(),
        archive_adapters::BlankedRestoreOutcome::SourceMismatch
    );
    assert_eq!(
        store
            .restore_blanked_message(row.id, &original, false)
            .await
            .unwrap(),
        archive_adapters::BlankedRestoreOutcome::WouldRestore
    );
    assert_eq!(
        body_and_state(&db.owner, f.workspace_a, at).await.1,
        "uncertain"
    );
    assert_eq!(
        store
            .restore_blanked_message(row.id, &original, true)
            .await
            .unwrap(),
        archive_adapters::BlankedRestoreOutcome::Restored
    );
    let (body, state, _) = body_and_state(&db.owner, f.workspace_a, at).await;
    assert_eq!(body.as_deref(), Some("original body"));
    assert_eq!(state, "visible");
    assert!(
        store
            .message(&db.auth_a, f.workspace_a, row.id)
            .await
            .is_ok()
    );
    assert_eq!(reconcile_jobs(&db.owner, row.id, "queued").await, 0);
    assert_eq!(reconcile_jobs(&db.owner, row.id, "cancelled").await, 1);
    assert_eq!(
        store
            .restore_blanked_message(row.id, &original, true)
            .await
            .unwrap(),
        archive_adapters::BlankedRestoreOutcome::NotBlanked
    );
    assert!(
        !store
            .list_blanked_messages()
            .await
            .unwrap()
            .iter()
            .any(|m| m.message_id == row.id)
    );
}

/// Stores one message with one attachment and returns the message and file IDs.
async fn attachment_message(
    db: &TestDb,
    source_ts: &str,
    slack_file_id: &str,
    mime_type: &str,
) -> (Uuid, Uuid) {
    let f = &db.fixture;
    db.store
        .apply_event(event(
            f.workspace_a,
            &format!("attachment-{slack_file_id}"),
            "T_SYN_A",
            "C_SYN_A",
            source_ts,
            source_ts,
            SourceKind::Event,
            upsert(
                "添付の合成本文",
                "U_SYN_A",
                None,
                vec![attachment_input(
                    slack_file_id,
                    "synthetic.bin",
                    mime_type,
                    5,
                )],
            ),
        ))
        .await
        .unwrap();
    let message = message_row(&db.owner, f.workspace_a, source_ts).await;
    let file_id: Uuid =
        sqlx::query_scalar("SELECT file_id FROM message_files WHERE message_id = $1")
            .bind(message.id)
            .fetch_one(&db.owner)
            .await
            .unwrap();
    (message.id, file_id)
}

fn attachment_input(slack_file_id: &str, name: &str, mime_type: &str, size: i64) -> FileInput {
    FileInput {
        slack_file_id: slack_file_id.to_owned(),
        name: name.to_owned(),
        mime_type: Some(mime_type.to_owned()),
        size: Some(size),
    }
}

async fn claim_attachment(db: &TestDb, file_id: Uuid) -> Option<JobLease> {
    db.store
        .claim_file_download_job(
            db.fixture.workspace_a,
            file_id,
            "synthetic-attachment-worker",
            Duration::seconds(30),
        )
        .await
        .unwrap()
}

async fn complete_attachment(
    db: &TestDb,
    lease: &JobLease,
    file_id: Uuid,
    object_ref: &str,
    checksum: [u8; 32],
) -> bool {
    db.store
        .complete_file_download(
            lease.id,
            lease.lease_token,
            file_id,
            object_ref,
            &checksum,
            "age-v1",
            "d0-age-x25519-v1",
        )
        .await
        .unwrap()
}

/// Register one synthetic object of the given size and publish it.
async fn publish_sized(
    db: &TestDb,
    file_id: Uuid,
    slack_file_id: &str,
    size: u64,
    fill: u8,
) -> String {
    let object_ref = Uuid::new_v4().to_string();
    let mut object = new_object(
        db,
        &object_ref,
        slack_file_id,
        ObjectOrigin::Fetched,
        HoldReason::NotReady,
        [fill; 32],
    );
    object.facts.content_bytes = size;
    object.facts.object_bytes = size + 200;
    db.store.register_file_object(&object).await.unwrap();
    let lease = claim_attachment(db, file_id).await.expect("lease");
    assert!(complete_attachment(db, &lease, file_id, &object_ref, [fill; 32]).await);
    object_ref
}

#[tokio::test]
#[ignore = "requires dedicated synthetic PostgreSQL"]
async fn postgres_attachment_of_a_new_size_waits_for_it_without_retiring_the_old_object() {
    const TS: &str = "1700002300.000001";
    const SLACK_FILE: &str = "F_SYN_KEEP";
    let db = setup().await;
    let workspace = db.fixture.workspace_a;
    let store = store_without_deletion(&db);
    let (message_id, file_id) = attachment_message(&db, TS, SLACK_FILE, "image/png").await;
    // A newer version of the message that declares this size.
    let edit = |version: &str, size: Option<i64>| {
        let mut input = attachment_input(SLACK_FILE, "synthetic.bin", "image/png", 0);
        input.size = size;
        event(
            workspace,
            &format!("kept-object-{version}"),
            "T_SYN_A",
            "C_SYN_A",
            TS,
            version,
            SourceKind::Event,
            upsert("添付の合成本文", "U_SYN_A", None, vec![input]),
        )
    };
    // What every route shows: the object the delivery route serves, if any.
    // The message list and the metadata route offer content only with it.
    let served = || async {
        let record = db
            .store
            .file_delivery_record(&db.auth_a, workspace, file_id)
            .await;
        let listed = listed_file(&db, message_id).await;
        let offered = listed.delivery != archive_core::FileDelivery::None;
        let metadata = db.store.file_metadata(&db.auth_a, workspace, file_id).await;
        match record {
            Ok(record) => {
                assert!(offered);
                assert_eq!(metadata.unwrap().delivery, listed.delivery);
                Some(record.object_ref)
            }
            Err(error) => {
                assert!(matches!(error, ArchiveError::Unavailable), "{error:?}");
                assert!(!offered);
                if let Ok(metadata) = metadata {
                    assert_eq!(metadata.delivery, archive_core::FileDelivery::None);
                }
                None
            }
        }
    };
    let retired = || async {
        sqlx::query_as::<_, (i64, i64)>(
            "SELECT (SELECT count(*) FROM file_object_retirements WHERE file_id = $1),
                    (SELECT count(*) FROM file_object_uuid_registry WHERE workspace_id = $2)",
        )
        .bind(file_id)
        .bind(workspace)
        .fetch_one(&db.owner)
        .await
        .unwrap()
    };
    let kept = |object_ref: String| {
        let db = &db;
        async move {
            let object = db.store.file_object(workspace, &object_ref).await.unwrap();
            assert_eq!(object.expect("ledger row").hold, None);
        }
    };
    let set_size = |size: i64| {
        sqlx::query("UPDATE files SET size_bytes = $2 WHERE id = $1")
            .bind(file_id)
            .bind(size)
            .execute(&db.owner)
    };
    let registry_before = retired().await.1;
    let first = publish_sized(&db, file_id, SLACK_FILE, 5, 0x51).await;
    assert_eq!(served().await, Some(first.clone()));

    // A new size hides the file.  Nothing is retired and no deletion is queued.
    store
        .apply_event(edit("1700002300.100001", Some(6)))
        .await
        .unwrap();
    assert_eq!(listed_file(&db, message_id).await.state, "pending");
    assert_eq!(served().await, None);
    assert_eq!(retired().await, (0, registry_before));
    kept(first.clone()).await;
    assert_eq!(
        db.store.refetch_file_ids(workspace).await.unwrap(),
        vec![SLACK_FILE.to_owned()]
    );
    let second = publish_sized(&db, file_id, SLACK_FILE, 6, 0x52).await;
    assert_eq!(served().await, Some(second.clone()));
    assert!(
        db.store
            .refetch_file_ids(workspace)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        !db.store
            .reset_outdated_file_row(workspace, file_id)
            .await
            .unwrap()
    );

    // The size can be written without applying a message version.  The row
    // stays ready, and the earlier object must not be shown.
    set_size(7).await.unwrap();
    assert_eq!(listed_file(&db, message_id).await.state, "ready");
    assert_eq!(served().await, None);
    assert_eq!(
        db.store.refetch_file_ids(workspace).await.unwrap(),
        vec![SLACK_FILE.to_owned()]
    );
    set_size(6).await.unwrap();
    assert_eq!(served().await, Some(second.clone()));
    set_size(7).await.unwrap();
    assert!(
        db.store
            .reset_outdated_file_row(workspace, file_id)
            .await
            .unwrap()
    );
    assert_eq!(listed_file(&db, message_id).await.state, "pending");
    assert!(
        !db.store
            .reset_outdated_file_row(workspace, file_id)
            .await
            .unwrap()
    );
    let third = publish_sized(&db, file_id, SLACK_FILE, 7, 0x53).await;
    assert_eq!(served().await, Some(third.clone()));

    // A version without a size keeps the object.  A later different size is
    // not seen as a change by the writer, and the object is still hidden.
    store
        .apply_event(edit("1700002300.200001", None))
        .await
        .unwrap();
    assert_eq!(served().await, Some(third.clone()));
    store
        .apply_event(edit("1700002300.300001", Some(8)))
        .await
        .unwrap();
    assert_eq!(served().await, None);
    assert_eq!(retired().await, (0, registry_before));
    for object_ref in [first, second, third] {
        kept(object_ref).await;
    }
}

fn new_object(
    db: &TestDb,
    object_ref: &str,
    slack_file_id: &str,
    origin: ObjectOrigin,
    hold: HoldReason,
    checksum: [u8; 32],
) -> NewFileObject {
    NewFileObject {
        workspace_id: db.fixture.workspace_a,
        object_ref: object_ref.to_owned(),
        slack_file_id: Some(slack_file_id.to_owned()),
        origin,
        hold,
        facts: synthetic_object_facts(checksum),
    }
}

async fn listed_file(db: &TestDb, message_id: Uuid) -> archive_core::FileMetadata {
    let page = db
        .store
        .messages(
            &db.auth_a,
            db.fixture.workspace_a,
            db.fixture.channel_a,
            PageRequest {
                limit: 50,
                cursor: None,
            },
        )
        .await
        .unwrap();
    page.items
        .into_iter()
        .find(|message| message.id == message_id)
        .expect("listed message")
        .files
        .into_iter()
        .next()
        .expect("listed file")
}

#[tokio::test]
#[ignore = "requires dedicated synthetic PostgreSQL"]
async fn postgres_attachment_ledger_publishes_only_matching_registrations() {
    let db = setup().await;
    let workspace = db.fixture.workspace_a;
    let (message_id, file_id) =
        attachment_message(&db, "1700002000.000001", "F_SYN_LEDGER", "image/png").await;
    let checksum = [0x31_u8; 32];
    let unregistered = Uuid::new_v4().to_string();
    let wrong_digest = Uuid::new_v4().to_string();
    let quarantined = Uuid::new_v4().to_string();
    db.store
        .register_file_object(&new_object(
            &db,
            &wrong_digest,
            "F_SYN_LEDGER",
            ObjectOrigin::Fetched,
            HoldReason::NotReady,
            [0x32; 32],
        ))
        .await
        .unwrap();
    db.store
        .register_file_object(&new_object(
            &db,
            &quarantined,
            "F_SYN_LEDGER",
            ObjectOrigin::Quarantine,
            HoldReason::Quarantined,
            checksum,
        ))
        .await
        .unwrap();
    for refused in [&unregistered, &wrong_digest, &quarantined] {
        let lease = claim_attachment(&db, file_id).await.expect("lease");
        assert!(!complete_attachment(&db, &lease, file_id, refused, checksum).await);
        assert_eq!(
            job_outcome(&db.owner, lease.id).await,
            (
                "cancelled".to_owned(),
                Some("file_object_unregistered".to_owned())
            )
        );
    }
    // A refused object reserves nothing.
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM file_object_uuid_allocations WHERE owner_file_id = $1"
        )
        .bind(file_id)
        .fetch_one(&db.owner)
        .await
        .unwrap(),
        0
    );
    assert_eq!(
        listed_file(&db, message_id).await.delivery,
        FileDelivery::None
    );

    let object_ref = Uuid::new_v4().to_string();
    let registration = new_object(
        &db,
        &object_ref,
        "F_SYN_LEDGER",
        ObjectOrigin::Fetched,
        HoldReason::NotReady,
        checksum,
    );
    assert_eq!(
        db.store.register_file_object(&registration).await.unwrap(),
        Registration::Created
    );
    assert_eq!(
        db.store.register_file_object(&registration).await.unwrap(),
        Registration::Existing(Some(HoldReason::NotReady))
    );
    let mut conflicting = registration.clone();
    conflicting.facts.object_sha256 = [0x99; 32];
    assert_eq!(
        db.store.register_file_object(&conflicting).await,
        Err(ArchiveError::InvalidInput("file_object_conflict"))
    );
    let lease = claim_attachment(&db, file_id).await.expect("lease");
    assert!(complete_attachment(&db, &lease, file_id, &object_ref, checksum).await);
    let released = db
        .store
        .file_object(workspace, &object_ref)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(released.hold, None);
    assert!(
        !db.store
            .set_file_object_hold(workspace, &object_ref, HoldReason::NotReady)
            .await
            .unwrap()
    );
    assert!(
        db.store
            .mark_file_object_verified(workspace, &object_ref)
            .await
            .unwrap()
    );

    let record = db
        .store
        .file_delivery_record(&db.auth_a, workspace, file_id)
        .await
        .unwrap();
    assert_eq!(record.content_bytes, 5);
    assert_eq!(record.content_kind, "text");
    assert_eq!(record.object_bytes, 205);
    assert_eq!(record.object_sha256, [0x11; 32]);
    // An image type from Slack does not make text bytes displayable.
    assert_eq!(record.metadata.delivery, FileDelivery::Download);
    assert_eq!(
        listed_file(&db, message_id).await.delivery,
        FileDelivery::Download
    );

    // A ready row whose ledger row is held is never delivered.
    sqlx::query(
        "UPDATE file_objects SET hold_reason = 'not_ready'
         WHERE workspace_id = $1 AND object_ref = $2",
    )
    .bind(workspace)
    .bind(&object_ref)
    .execute(&db.owner)
    .await
    .unwrap();
    assert_eq!(
        db.store
            .file_delivery_record(&db.auth_a, workspace, file_id)
            .await,
        Err(ArchiveError::NotFound)
    );
    assert_eq!(
        listed_file(&db, message_id).await.delivery,
        FileDelivery::None
    );

    // The ledger keeps its facts and rows for every role.
    for statement in [
        "UPDATE file_objects SET content_bytes = content_bytes + 1 WHERE object_ref = $1",
        "DELETE FROM file_objects WHERE object_ref = $1",
    ] {
        assert!(
            sqlx::query(statement)
                .bind(&object_ref)
                .execute(&db.owner)
                .await
                .is_err(),
            "{statement}"
        );
    }
    assert!(
        sqlx::query("TRUNCATE file_objects")
            .execute(&db.owner)
            .await
            .is_err()
    );
}

#[tokio::test]
#[ignore = "requires dedicated synthetic PostgreSQL"]
async fn postgres_attachment_rename_keeps_the_object_and_a_new_size_detaches_it() {
    let db = setup().await;
    let workspace = db.fixture.workspace_a;
    let (message_id, file_id) =
        attachment_message(&db, "1700002100.000001", "F_SYN_RENAME", "image/png").await;
    let checksum = [0x41_u8; 32];
    let object_ref = Uuid::new_v4().to_string();
    db.store
        .register_file_object(&new_object(
            &db,
            &object_ref,
            "F_SYN_RENAME",
            ObjectOrigin::Fetched,
            HoldReason::NotReady,
            checksum,
        ))
        .await
        .unwrap();
    let lease = claim_attachment(&db, file_id).await.expect("lease");
    assert!(complete_attachment(&db, &lease, file_id, &object_ref, checksum).await);

    let edit_text = |event_id: &str, version: &str, text: &str, input: FileInput| {
        event(
            workspace,
            event_id,
            "T_SYN_A",
            "C_SYN_A",
            "1700002100.000001",
            version,
            SourceKind::Event,
            upsert(text, "U_SYN_A", None, vec![input]),
        )
    };
    let edit = |event_id: &str, version: &str, input: FileInput| {
        edit_text(event_id, version, "添付の合成本文", input)
    };
    let retirements = || async {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM file_object_retirements WHERE file_id = $1",
        )
        .bind(file_id)
        .fetch_one(&db.owner)
        .await
        .unwrap()
    };
    // Editing only the text leaves the stored object published.
    db.store
        .apply_event(edit_text(
            "attachment-text-edited",
            "1700002100.500001",
            "本文だけの合成編集",
            attachment_input("F_SYN_RENAME", "synthetic.bin", "image/png", 5),
        ))
        .await
        .unwrap();
    assert_eq!(
        db.store
            .file_delivery_record(&db.auth_a, workspace, file_id)
            .await
            .unwrap()
            .object_ref,
        object_ref
    );
    assert_eq!(retirements().await, 0);
    db.store
        .apply_event(edit(
            "attachment-renamed",
            "1700002101.000001",
            attachment_input("F_SYN_RENAME", "renamed.bin", "image/jpeg", 5),
        ))
        .await
        .unwrap();
    let record = db
        .store
        .file_delivery_record(&db.auth_a, workspace, file_id)
        .await
        .unwrap();
    assert_eq!(record.metadata.name, "renamed.bin");
    assert_eq!(record.metadata.mime_type.as_deref(), Some("image/jpeg"));
    assert_eq!(record.object_ref, object_ref);
    assert_eq!(retirements().await, 0);

    db.store
        .apply_event(edit(
            "attachment-resized",
            "1700002102.000001",
            attachment_input("F_SYN_RENAME", "renamed.bin", "image/jpeg", 6),
        ))
        .await
        .unwrap();
    assert_eq!(listed_file(&db, message_id).await.state, "pending");
    assert_eq!(retirements().await, 1);
    // The old object stays recorded.
    assert!(
        db.store
            .file_object(workspace, &object_ref)
            .await
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
#[ignore = "requires dedicated synthetic PostgreSQL"]
async fn postgres_attachment_job_claim_covers_stopped_jobs_and_unavailable_files() {
    let db = setup().await;
    let workspace = db.fixture.workspace_a;
    let (message_id, file_id) =
        attachment_message(&db, "1700002200.000001", "F_SYN_CLAIM", "text/plain").await;
    let first = claim_attachment(&db, file_id).await.expect("queued job");
    assert_eq!(first.message_id, Some(message_id));
    // A live lease is never taken over.
    assert!(claim_attachment(&db, file_id).await.is_none());
    for stopped in [
        "UPDATE jobs SET lease_expires_at = clock_timestamp() - interval '1 second' WHERE id = $1",
        "UPDATE jobs SET state = 'blocked', lease_token = NULL, lease_expires_at = NULL WHERE id = $1",
        "UPDATE jobs SET state = 'failed', lease_token = NULL, lease_expires_at = NULL WHERE id = $1",
        "UPDATE jobs SET state = 'cancelled', lease_token = NULL, lease_expires_at = NULL WHERE id = $1",
        "UPDATE jobs SET state = 'retry_wait', next_run_at = clock_timestamp() + interval '1 day', lease_token = NULL, lease_expires_at = NULL WHERE id = $1",
    ] {
        sqlx::query(stopped)
            .bind(first.id)
            .execute(&db.owner)
            .await
            .unwrap();
        let again = claim_attachment(&db, file_id).await.expect(stopped);
        assert_eq!(again.id, first.id);
        assert_ne!(again.lease_token, first.lease_token);
    }
    sqlx::query("DELETE FROM jobs WHERE id = $1")
        .bind(first.id)
        .execute(&db.owner)
        .await
        .unwrap();
    let recreated = claim_attachment(&db, file_id).await.expect("missing job");
    assert_ne!(recreated.id, first.id);

    assert_eq!(
        db.store
            .mark_file_unavailable(workspace, "F_SYN_CLAIM", UnavailableReason::NotFound)
            .await
            .unwrap(),
        UnavailableOutcome::Marked
    );
    let listed = listed_file(&db, message_id).await;
    assert_eq!(listed.state, "failed");
    assert_eq!(listed.unavailable_reason.as_deref(), Some("not_found"));
    assert_eq!(
        db.store
            .mark_file_unavailable(workspace, "F_SYN_NOWHERE", UnavailableReason::Other)
            .await
            .unwrap(),
        UnavailableOutcome::NoFileRow
    );

    // A later successful fetch publishes the file and clears the reason.
    let checksum = [0x51_u8; 32];
    let object_ref = Uuid::new_v4().to_string();
    db.store
        .register_file_object(&new_object(
            &db,
            &object_ref,
            "F_SYN_CLAIM",
            ObjectOrigin::Fetched,
            HoldReason::NotReady,
            checksum,
        ))
        .await
        .unwrap();
    sqlx::query("UPDATE jobs SET state = 'queued', lease_token = NULL, lease_expires_at = NULL WHERE id = $1")
        .bind(recreated.id)
        .execute(&db.owner)
        .await
        .unwrap();
    let lease = claim_attachment(&db, file_id).await.expect("lease");
    assert!(complete_attachment(&db, &lease, file_id, &object_ref, checksum).await);
    assert_eq!(listed_file(&db, message_id).await.unavailable_reason, None);
    assert_eq!(
        sqlx::query_scalar::<_, Option<String>>(
            "SELECT unavailable_reason FROM files WHERE id = $1"
        )
        .bind(file_id)
        .fetch_one(&db.owner)
        .await
        .unwrap(),
        None
    );
    assert!(claim_attachment(&db, file_id).await.is_none());
    assert_eq!(
        db.store
            .mark_file_unavailable(workspace, "F_SYN_CLAIM", UnavailableReason::Other)
            .await
            .unwrap(),
        UnavailableOutcome::AlreadyStored
    );

    // Without a visible message there is nothing to publish to.
    let (_, unlinked_file) =
        attachment_message(&db, "1700002201.000001", "F_SYN_UNLINKED", "text/plain").await;
    sqlx::query("DELETE FROM message_files WHERE file_id = $1")
        .bind(unlinked_file)
        .execute(&db.owner)
        .await
        .unwrap();
    assert!(claim_attachment(&db, unlinked_file).await.is_none());
}

#[tokio::test]
#[ignore = "requires dedicated synthetic PostgreSQL"]
async fn postgres_file_access_log_needs_an_explicit_grant() {
    let db = setup().await;
    let workspace = db.fixture.workspace_a;
    // The log accepts any principal ID; a fresh one counts only this test.
    let principal = Uuid::new_v4();
    let file_id = Uuid::new_v4();
    let record = |file: Option<Uuid>, outcome| {
        db.store
            .record_file_access(workspace, principal, file, outcome)
    };
    assert_eq!(
        record(Some(file_id), FileAccessOutcome::Served).await,
        Err(ArchiveError::Unavailable)
    );
    sqlx::query("GRANT INSERT ON file_access_log TO slacklogger_app")
        .execute(&db.owner)
        .await
        .unwrap();
    let results = [
        record(Some(file_id), FileAccessOutcome::Served).await,
        record(Some(file_id), FileAccessOutcome::Unavailable).await,
        record(None, FileAccessOutcome::Denied).await,
        record(Some(file_id), FileAccessOutcome::Denied).await,
        record(None, FileAccessOutcome::Served).await,
    ];
    let read_back = sqlx::query("SELECT count(*) FROM file_access_log")
        .fetch_one(db.store.pool())
        .await;
    sqlx::query("REVOKE INSERT ON file_access_log FROM slacklogger_app")
        .execute(&db.owner)
        .await
        .unwrap();
    assert_eq!(results[..3], [Ok(()), Ok(()), Ok(())]);
    for refused in &results[3..] {
        assert_eq!(
            *refused,
            Err(ArchiveError::InvalidInput("invalid_file_access"))
        );
    }
    // The writer cannot read the log.
    assert!(read_back.is_err());
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM file_access_log WHERE workspace_id = $1 AND principal_id = $2"
        )
        .bind(workspace)
        .bind(principal)
        .fetch_one(&db.owner)
        .await
        .unwrap(),
        3
    );
}

fn listed_unresolved(
    slack_file_id: &str,
    reason: UnresolvedFileReason,
    attachment_index: u64,
) -> UnresolvedFileInput {
    UnresolvedFileInput {
        slack_file_id: slack_file_id.to_owned(),
        name: None,
        mime_type: None,
        size: None,
        reason,
        lineage: AttachmentLineage {
            source_file_sha256: "d".repeat(64),
            record_index: 0,
            attachment_index,
            parser_revision: "slack-standard-offline-v5".into(),
        },
    }
}

fn listing(files: Vec<FileInput>, listed: Vec<UnresolvedFileInput>) -> Change {
    let mut change = upsert("synthetic listing", "U_SYN_A", None, files);
    if let Change::Upsert {
        unresolved_files, ..
    } = &mut change
    {
        *unresolved_files = listed;
    }
    change
}

/// The IDs a reader sees on one message: files, then unresolved references
/// with their stored label.
async fn shown_attachments(
    db: &TestDb,
    message_id: Uuid,
) -> (Vec<String>, Vec<(String, Option<String>)>) {
    let message = db
        .store
        .message(&db.auth_a, db.fixture.workspace_a, message_id)
        .await
        .unwrap();
    let files: Vec<String> =
        sqlx::query_scalar("SELECT f.slack_file_id FROM files f WHERE f.id = ANY($1) ORDER BY 1")
            .bind(message.files.iter().map(|file| file.id).collect::<Vec<_>>())
            .fetch_all(&db.owner)
            .await
            .unwrap();
    let unresolved = message
        .unresolved_files
        .into_iter()
        .map(|file| (file.slack_file_id, file.availability))
        .collect();
    (files, unresolved)
}

#[tokio::test]
#[ignore = "requires guarded disposable PostgreSQL owner/app roles; run serially"]
async fn linked_unresolved_file_is_shown_and_keeps_collector_reads_unchanged() {
    use UnresolvedFileReason::{MetadataMissing, Tombstoned};
    let db = setup().await;
    let f = &db.fixture;
    let store = store_without_deletion(&db);
    let (saved, other) = ("F_SYN_SAVED", "F_SYN_HIDDEN");
    let at = "1700000150.000001";
    let read = |name: &str, version: &str, change: Change| {
        event(
            f.workspace_a,
            name,
            "T_SYN_A",
            "C_SYN_A",
            at,
            version,
            SourceKind::History,
            change,
        )
    };
    let original = listing(
        vec![],
        vec![
            listed_unresolved(saved, MetadataMissing, 0),
            listed_unresolved(other, MetadataMissing, 1),
        ],
    );
    assert_eq!(
        store
            .apply_event(read("listed", at, original.clone()))
            .await
            .unwrap(),
        ApplyOutcome::Applied
    );
    let message_id = message_row(&db.owner, f.workspace_a, at).await.id;

    let input = FileInput {
        slack_file_id: saved.to_owned(),
        name: "synthetic-saved.txt".to_owned(),
        mime_type: Some("text/plain".to_owned()),
        size: Some(9),
    };
    let created = LinkOutcome::Linked {
        created: true,
        links: 1,
    };
    let check = store
        .link_unresolved_file(f.workspace_a, &input, false)
        .await
        .unwrap();
    assert_eq!(check, created);
    assert_eq!(attachment_link_counts(&db, saved).await, (0, 0));
    let applied = store
        .link_unresolved_file(f.workspace_a, &input, true)
        .await
        .unwrap();
    assert_eq!(applied, created);
    assert_eq!(attachment_link_counts(&db, saved).await, (1, 0));
    assert_eq!(
        store
            .link_unresolved_file(f.workspace_a, &input, true)
            .await
            .unwrap(),
        LinkOutcome::Unchanged
    );
    // Another workspace never sees the reference.
    assert_eq!(
        store
            .link_unresolved_file(f.workspace_b, &input, true)
            .await
            .unwrap(),
        LinkOutcome::NoReference
    );

    let labelled = |apply| {
        let store = store.clone();
        let workspace = f.workspace_a;
        async move {
            store
                .label_unresolved_files(
                    workspace,
                    UnresolvedAvailability::FreePlanHidden,
                    &[other.to_owned()],
                    apply,
                )
                .await
                .unwrap()
        }
    };
    assert_eq!(labelled(false).await, 1);
    assert_eq!(labelled(true).await, 1);
    assert_eq!(labelled(true).await, 0);
    assert_eq!(
        shown_attachments(&db, message_id).await,
        (
            vec![saved.to_owned()],
            vec![(other.to_owned(), Some("free_plan_hidden".to_owned()))]
        )
    );

    // The collector reads the same version again: unchanged, and with either
    // attachment since deleted on Slack. None of these is a conflict.
    assert_eq!(
        store
            .apply_event(read("reread", at, original))
            .await
            .unwrap(),
        ApplyOutcome::Duplicate
    );
    for (name, first, second) in [
        ("other-deleted", MetadataMissing, Tombstoned),
        ("saved-deleted", Tombstoned, MetadataMissing),
    ] {
        let change = listing(
            vec![],
            vec![
                listed_unresolved(saved, first, 0),
                listed_unresolved(other, second, 1),
            ],
        );
        assert_eq!(
            store.apply_event(read(name, at, change)).await.unwrap(),
            ApplyOutcome::Duplicate,
            "{name}"
        );
    }
    assert_eq!(
        body_and_state(&db.owner, f.workspace_a, at).await.1,
        "visible"
    );
    assert_eq!(attachment_link_counts(&db, saved).await, (1, 0));

    // An edit that still lists the file keeps the link and drops its row.
    let edit = listing(vec![], vec![listed_unresolved(saved, MetadataMissing, 0)]);
    assert_eq!(
        store
            .apply_event(read("edited", "1700000151.000001", edit))
            .await
            .unwrap(),
        ApplyOutcome::Applied
    );
    assert_eq!(attachment_link_counts(&db, saved).await, (1, 0));
    assert_eq!(unresolved_count(&db).await, 0);
    assert_eq!(
        shown_attachments(&db, message_id).await,
        (vec![saved.to_owned()], vec![])
    );
    // An edit that removes it detaches the link, and it is not linked again.
    assert_eq!(
        store
            .apply_event(read(
                "removed",
                "1700000152.000001",
                listing(vec![], vec![])
            ))
            .await
            .unwrap(),
        ApplyOutcome::Applied
    );
    assert_eq!(attachment_link_counts(&db, saved).await, (0, 1));
    assert_eq!(
        store
            .link_unresolved_file(f.workspace_a, &input, true)
            .await
            .unwrap(),
        LinkOutcome::NoReference
    );

    // A reference Slack reports as deleted is not linked.
    let deleted_at = "1700000153.000001";
    let deleted = event(
        f.workspace_a,
        "deleted-reference",
        "T_SYN_A",
        "C_SYN_A",
        deleted_at,
        deleted_at,
        SourceKind::History,
        listing(vec![], vec![listed_unresolved("F_SYN_GONE", Tombstoned, 0)]),
    );
    assert_eq!(
        store.apply_event(deleted).await.unwrap(),
        ApplyOutcome::Applied
    );
    let gone = FileInput {
        slack_file_id: "F_SYN_GONE".to_owned(),
        ..input.clone()
    };
    assert_eq!(
        store
            .link_unresolved_file(f.workspace_a, &gone, true)
            .await
            .unwrap(),
        LinkOutcome::NoReference
    );
    assert_eq!(attachment_link_counts(&db, "F_SYN_GONE").await, (0, 0));
}

// Mention statistics (`docs/mention-stats.md`).  Every person, channel and
// message below is synthetic.
const VIEW: &str = "UMVIEWER001";
const ANN: &str = "UMANN000001";
const BEN: &str = "UMBEN000001";
const CARL: &str = "UMCARL00001";
const BOT_USER: &str = "UMBOTUSER01";
const BOT_EXPORT: &str = "UMBOTEXPRT1";
const BOT_DIRECTORY: &str = "UMBOTDIREC1";
const SECRET_TEXT: &str = "synthetic private wording";

/// Name, received, replied, unanswered, median seconds and broadcasts.
type PersonRow<'a> = (&'a str, u64, u64, u64, Option<i64>, Option<u64>);

/// 2026-11-09, a Monday, 09:00 in Japan.
const MENTION_BASE: i64 = 1_794_182_400;

/// Inserts one stored message at `MENTION_BASE + seconds` and returns its ts.
#[allow(clippy::too_many_arguments)]
async fn mention_row(
    db: &TestDb,
    channel: Uuid,
    seconds: i64,
    root: Option<&str>,
    author: &str,
    subtype: Option<&str>,
    state: &str,
    text: &str,
) -> (Uuid, String) {
    let id = Uuid::new_v4();
    let at = MENTION_BASE + seconds;
    let source_ts = format!("{at}.000001");
    sqlx::query(
        "INSERT INTO messages (id, workspace_id, channel_id, source_team_id, source_channel_id,
             source_ts, source_ts_micros, thread_root_ts, author_slack_user_id, subtype, state,
             body_text, content_version, source_version_micros, content_hash, created_at)
         VALUES ($1, $2, $3, 'T_SYN_A', (SELECT slack_channel_id FROM channels WHERE id = $3), $4, $5, $6, $7, $8, $9, $10, $4, $5, $11,
             to_timestamp($5 / 1000000.0))",
    )
    .bind(id)
    .bind(db.fixture.workspace_a)
    .bind(channel)
    .bind(&source_ts)
    .bind(at * 1_000_000 + 1)
    .bind(root)
    .bind(author)
    .bind(subtype)
    .bind(state)
    .bind(text)
    .bind(sha256(text.as_bytes()))
    .execute(&db.owner)
    .await
    .expect("synthetic mention message");
    (id, source_ts)
}

async fn mention_sql(db: &TestDb, statement: &'static str) {
    sqlx::query(statement)
        .execute(&db.owner)
        .await
        .expect("synthetic mention setup");
}

#[tokio::test]
#[ignore = "requires dedicated synthetic PostgreSQL"]
async fn mention_statistics_cover_unjoined_private_channels_without_their_content() {
    let db = setup().await;
    let f = &db.fixture;
    let ws = f.workspace_a;
    // The web role's grants for names and bot flags.
    mention_sql(
        &db,
        "GRANT SELECT (workspace_id, slack_user_id, display_name, deleted, is_bot)
         ON legacy_user_profiles TO slacklogger_app",
    )
    .await;
    mention_sql(
        &db,
        "GRANT SELECT ON workspace_directory_accounts TO slacklogger_app",
    )
    .await;
    for (user, name, bot_id) in [
        (VIEW, "Viewer", None),
        (ANN, "Ann", None),
        (BEN, "Ben", None),
        (CARL, "Carl", None),
        (BOT_USER, "Bot user", Some("BSYNTHETIC1")),
    ] {
        sqlx::query(
            "INSERT INTO slack_users (workspace_id, slack_user_id, display_name, bot_id)
             VALUES ($1, $2, $3, $4)",
        )
        .bind(ws)
        .bind(user)
        .bind(name)
        .bind(bot_id)
        .execute(&db.owner)
        .await
        .unwrap();
    }
    sqlx::query(
        "INSERT INTO legacy_user_profiles
             (workspace_id, slack_user_id, display_name, deleted, is_bot, is_app_user, source_sha256)
         VALUES ($1, $2, 'Export bot', false, true, false, repeat('a', 64))",
    )
    .bind(ws)
    .bind(BOT_EXPORT)
    .execute(&db.owner)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO workspace_directory_accounts
             (workspace_id, slack_user_id, source_team_id, eligible, observed_at, fresh_until,
              account_kind)
         VALUES ($1, $2, 'TSYNTHETIC', false, now(), now() + interval '1 day', 'bot')",
    )
    .bind(ws)
    .bind(BOT_DIRECTORY)
    .execute(&db.owner)
    .await
    .unwrap();
    // Principal A signs in as VIEW and is in channel A only.
    sqlx::query("UPDATE slack_identity_links SET slack_user_id = $2 WHERE workspace_id = $1")
        .bind(ws)
        .bind(VIEW)
        .execute(&db.owner)
        .await
        .unwrap();
    sqlx::query("UPDATE memberships SET slack_user_id = $2 WHERE workspace_id = $1")
        .bind(ws)
        .bind(VIEW)
        .execute(&db.owner)
        .await
        .unwrap();

    let secret = Uuid::new_v4();
    let stopped = isolated_channel_id(f);
    sqlx::query("INSERT INTO private_channel_policies (workspace_id, enabled) VALUES ($1, true)")
        .bind(ws)
        .execute(&db.owner)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO channels (id, workspace_id, slack_channel_id, name, kind, collected)
         VALUES ($1, $2, 'CMSECRET0001', 'synthetic-secret', 'private', true)",
    )
    .bind(secret)
    .bind(ws)
    .execute(&db.owner)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO collection_targets (workspace_id, channel_id, approved_scope, enabled)
         VALUES ($1, $2, 'messages', true)",
    )
    .bind(ws)
    .bind(secret)
    .execute(&db.owner)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE collection_targets SET enabled = false WHERE workspace_id = $1 AND channel_id = $2",
    )
    .bind(ws)
    .bind(stopped)
    .execute(&db.owner)
    .await
    .unwrap();
    for (channel, user, state) in [
        (f.channel_a, ANN, "active"),
        (secret, ANN, "active"),
        (secret, BEN, "active"),
        (f.channel_a, BEN, "inactive"),
    ] {
        sqlx::query(
            "INSERT INTO memberships
                 (workspace_id, channel_id, slack_user_id, state, checked_at, fresh_until)
             VALUES ($1, $2, $3, $4, now(), now() + interval '1 day')",
        )
        .bind(ws)
        .bind(channel)
        .bind(user)
        .bind(state)
        .execute(&db.owner)
        .await
        .unwrap();
    }

    let a = f.channel_a;
    let m = |user: &str| format!("<@{user}>");
    // Ann answers after 600 s; Ben posts in the thread after 700 s; Carl never.
    let (first_id, root) = mention_row(
        &db,
        a,
        0,
        None,
        VIEW,
        None,
        "visible",
        &format!("{} {} {} please", m(ANN), m(BEN), m(CARL)),
    )
    .await;
    mention_row(&db, a, 600, Some(&root), ANN, None, "visible", "on it").await;
    // A mention inside the thread, answered after 300 s.
    let text = format!("{} again", m(ANN));
    mention_row(&db, a, 700, Some(&root), BEN, None, "visible", &text).await;
    mention_row(&db, a, 1_000, Some(&root), ANN, None, "visible", "done").await;
    // Not answered, in the private channel the viewer is not in.  A post in the
    // channel itself is not an answer.
    let text = format!("{} {} {SECRET_TEXT}", m(ANN), m(VIEW));
    mention_row(&db, secret, 86_400, None, BEN, None, "visible", &text).await;
    mention_row(&db, secret, 86_500, None, ANN, None, "visible", "mainline").await;
    let text = "<!channel> hi <!subteam^SSYNTHETIC1|@team>";
    mention_row(&db, a, 172_800, None, ANN, None, "visible", text).await;
    // Bots: as senders (counted apart) and as targets (never shown).
    mention_row(&db, a, 172_900, None, BOT_USER, None, "visible", &m(ANN)).await;
    let text = format!("{} {} {}", m(BOT_USER), m(BOT_EXPORT), m(BOT_DIRECTORY));
    mention_row(&db, a, 173_000, None, VIEW, None, "visible", &text).await;
    // Not counted: a Slack notice, a hidden row and a channel no longer collected.
    mention_row(
        &db,
        a,
        173_100,
        None,
        VIEW,
        Some("channel_topic"),
        "visible",
        &m(BEN),
    )
    .await;
    mention_row(&db, a, 173_200, None, VIEW, None, "deleted", &m(BEN)).await;
    mention_row(&db, stopped, 173_300, None, VIEW, None, "visible", &m(BEN)).await;
    // The week before: only in the weekly trend.
    mention_row(&db, a, -6 * 86_400, None, BEN, None, "visible", &m(ANN)).await;

    let at = |seconds: i64| DateTime::<Utc>::from_timestamp(seconds, 0).unwrap();
    // The Japanese week of 2026-11-09.
    let start = MENTION_BASE - 9 * 3_600;
    let period = MentionPeriod::new(at(start), at(start + 7 * 86_400)).unwrap();
    let overview = db
        .store
        .mention_overview(&db.auth_a, ws, period)
        .await
        .unwrap();
    assert_eq!(overview.me.as_deref(), Some(VIEW));
    let rows: Vec<PersonRow<'_>> = overview
        .people
        .iter()
        .map(|p| {
            (
                p.name.as_deref().unwrap_or(""),
                p.counts.received,
                p.counts.replied,
                p.counts.unreplied,
                p.counts.reply_seconds_median,
                p.broadcast,
            )
        })
        .collect();
    assert_eq!(
        rows,
        [
            ("Ann", 3, 2, 1, Some(450), Some(0)),
            ("Carl", 1, 0, 1, None, None),
            ("Viewer", 1, 0, 1, None, Some(1)),
            ("Ben", 1, 1, 0, Some(700), Some(0)),
        ]
    );
    assert_eq!(
        overview.totals,
        MentionTotals {
            received: 6,
            replied: 3,
            unreplied: 3,
            broadcast_messages: 1,
            user_group_messages: 1,
            from_bots: 1,
        }
    );

    let detail = db
        .store
        .mention_detail(&db.auth_a, ws, ANN, period)
        .await
        .unwrap();
    assert_eq!(detail.name.as_deref(), Some("Ann"));
    assert_eq!(detail.summary, overview.people[0].counts);
    assert_eq!(detail.weeks.len(), 12);
    let weeks: Vec<(&str, u64, u64)> = detail
        .weeks
        .iter()
        .filter(|week| week.received > 0)
        .map(|week| (week.week_start.as_str(), week.received, week.unreplied))
        .collect();
    assert_eq!(weeks, [("2026-11-02", 1, 1), ("2026-11-09", 3, 1)]);
    let channels: Vec<(&str, &str, bool, u64, u64)> = detail
        .channels
        .iter()
        .map(|c| {
            (
                c.name.as_str(),
                c.kind.as_str(),
                c.member,
                c.received,
                c.unreplied,
            )
        })
        .collect();
    assert_eq!(
        channels,
        [
            ("synthetic-a", "public", true, 2, 0),
            ("synthetic-secret", "private", false, 1, 1),
        ]
    );
    // The unjoined private channel: its name, time and sender, and nothing that
    // opens it.
    assert_eq!(detail.unreplied_total, 1);
    let waiting = &detail.unreplied[0];
    assert_eq!(waiting.channel_name, "synthetic-secret");
    assert_eq!(waiting.sender_name.as_deref(), Some("Ben"));
    assert_eq!(
        (waiting.member, waiting.channel_id, waiting.message_id),
        (false, None, None)
    );
    let wire = serde_json::to_string(&(&overview, &detail)).unwrap();
    for hidden in [SECRET_TEXT, &secret.to_string(), "CMSECRET0001", "please"] {
        assert!(!wire.contains(hidden));
    }
    assert!(!wire.contains("\"message_id\""));

    // In a joined channel the mention can be opened, still without its text.
    let carl = db
        .store
        .mention_detail(&db.auth_a, ws, CARL, period)
        .await
        .unwrap();
    assert_eq!(carl.unreplied[0].message_id, Some(first_id));
    assert_eq!(carl.unreplied[0].channel_id, Some(a));
    assert!(!serde_json::to_string(&carl).unwrap().contains("please"));

    for bot in [BOT_USER, BOT_EXPORT, BOT_DIRECTORY, "USLACKBOT"] {
        assert!(matches!(
            db.store.mention_detail(&db.auth_a, ws, bot, period).await,
            Err(ArchiveError::NotFound)
        ));
    }
    assert!(matches!(
        db.store
            .mention_detail(&db.auth_a, ws, "not-a-user", period)
            .await,
        Err(ArchiveError::InvalidInput("invalid_mention_user"))
    ));
    // Someone from another workspace gets nothing, and so does a member whose
    // memberships are no longer fresh.
    assert!(matches!(
        db.store.mention_overview(&db.auth_b, ws, period).await,
        Err(ArchiveError::NotFound)
    ));
    sqlx::query(
        "UPDATE memberships SET fresh_until = now() - interval '1 second',
             checked_at = now() - interval '1 hour'
         WHERE workspace_id = $1 AND slack_user_id = $2",
    )
    .bind(ws)
    .bind(VIEW)
    .execute(&db.owner)
    .await
    .unwrap();
    assert!(matches!(
        db.store.mention_overview(&db.auth_a, ws, period).await,
        Err(ArchiveError::NotFound)
    ));
    assert!(matches!(
        db.store.mention_detail(&db.auth_a, ws, ANN, period).await,
        Err(ArchiveError::NotFound)
    ));
}
