//! Public offline runner -> real PgStore regression, not deployable CLI proof.
//!
//! Run the single ignored test only in a NEW, UNSEEDED private Linux PG17/TDE
//! lane, after the sole WSL operator has frozen this source. Required env:
//! SLACKLOGGER_MODE=d0 and SLACKLOGGER_D0_ISOLATED_OFFLINE_IMPORT_TEST=1.
//! TEST_DATABASE_URL / TEST_APP_DATABASE_URL must use the exact guarded target
//! and owner/app roles below. No URL, SQL error, body, or query data is printed.
//!
//! This test migrates and seeds only its fresh lane. All synthetic rows/jobs
//! remain afterward. The fault trigger is removed only by its own generated
//! name; its inert test-owned function is retained. Failed lanes are retained
//! too: rerun in a new lane, never reset/truncate/clean an existing database.

#[path = "support/d0_isolation.rs"]
mod d0_isolation;

use std::{collections::BTreeMap, str::FromStr, time::Duration};

use archive_adapters::{ImportCheckpointState, PgStore};
use archive_core::{
    Change, ImportHeldRecord, ImportPageMetadata, ImportScope, ImportScopeLink,
    ImportSourcePageState, IngestPage, SourceKind,
};
use archive_sources::{
    HoldReason, ImportBatch, ImportCommitOutcome, ImportMapping, ImportParser, ImportProvenance,
    ImportRunError, ImportStore, OfflineImportOptions, OfflineImportReport, StoreError,
    offline_import_identity, run_offline_import,
};
use async_trait::async_trait;
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::{
    ConnectOptions, PgPool, Row,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use uuid::Uuid;

const OPT_IN: &str = "SLACKLOGGER_D0_ISOLATED_OFFLINE_IMPORT_TEST";
const TARGET: &str = "127.0.0.1:55433/slacklogger_tde_test";
const DAILY: &[u8] = include_bytes!("../../../tests/fixtures/offline/daily_messages.json");
const MIXED: &[u8] = include_bytes!("../../../tests/fixtures/offline/mixed_held.json");
const EDITED: &[u8] =
    include_bytes!("../../../tests/fixtures/offline_pgstore/edited_snapshot.json");
const OLDER: &[u8] = include_bytes!("../../../tests/fixtures/offline_pgstore/older_snapshot.json");
const TOMBSTONE: &[u8] = include_bytes!("../../../tests/fixtures/offline_pgstore/tombstone.json");
const TOMBSTONED: &[u8] =
    include_bytes!("../../../tests/fixtures/offline_pgstore/tombstoned_snapshot.json");
const ROLLBACK: &[u8] =
    include_bytes!("../../../tests/fixtures/offline_pgstore/rollback_page.json");

// Known application tables only. Migration bookkeeping and extension-owned
// TDE key configuration may exist, but no application/demo rows may exist.
const UNSEEDED_TABLES: &[&str] = &[
    "principals",
    "identity_links",
    "sessions",
    "workspaces",
    "slack_users",
    "slack_identity_links",
    "channels",
    "collection_targets",
    "memberships",
    "channel_grants",
    "messages",
    "message_revisions",
    "deletion_tombstones",
    "event_inbox",
    "ingest_checkpoints",
    "files",
    "message_files",
    "jobs",
    "embedding_models",
    "embeddings",
    "import_page_reports",
    "import_held_records",
    "file_object_retirements",
    "file_object_uuid_allocations",
    "file_object_uuid_registry",
    "import_scopes",
    "import_scope_links",
    "import_scope_pages",
    "import_thread_roots",
    "import_scope_failures",
    "collector_channel_state",
];

// Deliberately never require E: Debug, and never include external data in labels.
fn safe<T, E>(result: Result<T, E>, label: &'static str) -> T {
    match result {
        Ok(value) => value,
        Err(_) => panic!("{label}"),
    }
}

fn exact_url_text(url: &str, role: &str) -> bool {
    if url.len() > 4096 || url.chars().any(char::is_control) {
        return false;
    }
    let Some((scheme, rest)) = url.split_once("://") else {
        return false;
    };
    let Some((userinfo, target)) = rest.rsplit_once('@') else {
        return false;
    };
    matches!(scheme, "postgres" | "postgresql")
        && target == TARGET
        && userinfo.split(':').next() == Some(role)
}

fn pg17_options(owner_url: &str, app_url: &str) -> Option<(PgConnectOptions, PgConnectOptions)> {
    // Reject URL aliases/query/fragment overrides even if the URL parser would
    // canonicalize them to the guarded endpoint. Passwords remain opaque.
    if !exact_url_text(owner_url, "slacklogger_owner")
        || !exact_url_text(app_url, "slacklogger_app")
    {
        return None;
    }
    let owner = PgConnectOptions::from_str(owner_url).ok()?;
    let app = PgConnectOptions::from_str(app_url).ok()?;
    let exact = [&owner, &app].into_iter().all(|options| {
        options.get_socket().is_none()
            && options.get_host() == "127.0.0.1"
            && options.get_port() == 55433
            && options.get_database() == Some("slacklogger_tde_test")
    }) && owner.get_username() == "slacklogger_owner"
        && app.get_username() == "slacklogger_app";
    exact.then(|| {
        (
            owner.disable_statement_logging(),
            app.disable_statement_logging(),
        )
    })
}

fn opted_in(mode: Option<&str>, opt_in: Option<&str>) -> bool {
    mode == Some("d0") && opt_in == Some("1")
}

fn loopback_interfaces(dev: &str) -> bool {
    let mut lines = dev.lines();
    if !lines.next().is_some_and(|line| line.contains("Inter-"))
        || !lines.next().is_some_and(|line| line.contains("face"))
    {
        return false;
    }
    let records: Vec<_> = lines.collect();
    records.len() == 1
        && records[0].split_once(':').is_some_and(|(name, counters)| {
            name.trim() == "lo"
                && counters.split_whitespace().count() == 16
                && counters
                    .split_whitespace()
                    .all(|value| value.parse::<u64>().is_ok())
        })
}

fn loopback_ipv4_routes(routes: &str) -> bool {
    let mut lines = routes.lines();
    if !lines
        .next()
        .is_some_and(|line| line.split_whitespace().next() == Some("Iface"))
    {
        return false;
    }
    lines.all(|line| {
        let fields: Vec<_> = line.split_whitespace().collect();
        fields.len() == 11 && fields[0] == "lo"
    })
}

fn loopback_ipv6_routes(routes: &str) -> bool {
    routes.lines().all(|line| {
        let fields: Vec<_> = line.split_whitespace().collect();
        fields.len() == 10 && fields[9] == "lo"
    })
}

fn require_private_linux_network() {
    let mode = std::env::var("SLACKLOGGER_MODE").ok();
    let opt_in = std::env::var(OPT_IN).ok();
    assert!(
        opted_in(mode.as_deref(), opt_in.as_deref()),
        "offline DB regression requires D0 and explicit fresh-lane opt-in"
    );
    safe(
        d0_isolation::require(),
        "private D0 isolation proof rejected",
    );
    #[cfg(target_os = "linux")]
    {
        let dev = safe(
            std::fs::read_to_string("/proc/net/dev"),
            "read private interfaces",
        );
        let v4 = safe(
            std::fs::read_to_string("/proc/net/route"),
            "read private IPv4 routes",
        );
        let v6 = safe(
            std::fs::read_to_string("/proc/net/ipv6_route"),
            "read private IPv6 routes",
        );
        assert!(
            loopback_interfaces(&dev),
            "private namespace must have only loopback"
        );
        assert!(
            loopback_ipv4_routes(&v4),
            "non-loopback or unreadable IPv4 route shape"
        );
        assert!(
            loopback_ipv6_routes(&v6),
            "non-loopback or unreadable IPv6 route shape"
        );
    }
    #[cfg(not(target_os = "linux"))]
    panic!("offline DB regression requires the sole WSL operator's private Linux lane");
}

fn fixture_mapping() -> ImportMapping {
    safe(
        ImportMapping::single(
            Uuid::from_u128(0x11111111_1111_4111_8111_111111111111),
            Uuid::from_u128(0x22222222_2222_4222_8222_222222222222),
            "T_SYN_OFFLINE_PG",
            "C_SYN_OFFLINE_PG",
        ),
        "prepare synthetic parser mapping",
    )
}

fn provenance(observed_at: &str) -> ImportProvenance {
    safe(
        ImportProvenance::new("synthetic:offline-pgstore", observed_at, SourceKind::Import),
        "prepare metadata-only synthetic provenance",
    )
}

fn parse_original(input: &[u8], mapping: &ImportMapping) -> ImportBatch {
    safe(
        ImportParser::default().parse(
            input,
            mapping,
            SourceKind::Import,
            provenance("2026-10-02T00:00:00Z"),
        ),
        "parse checked-in fabricated original bytes",
    )
}

fn sha256(input: &[u8]) -> String {
    format!("{:x}", Sha256::digest(input))
}

#[test]
fn exact_pg17_url_guard_is_read_only_and_rejects_aliases_and_overrides() {
    let owner = "postgres://slacklogger_owner:synthetic@127.0.0.1:55433/slacklogger_tde_test";
    let app = "postgres://slacklogger_app:synthetic@127.0.0.1:55433/slacklogger_tde_test";
    assert!(
        pg17_options(owner, app).is_some(),
        "exact synthetic URLs should parse"
    );
    for invalid in [
        "not-a-url".to_owned(),
        app.replace("127.0.0.1", "localhost"),
        app.replace("127.0.0.1", "192.0.2.1"),
        app.replace("127.0.0.1", "127.1"),
        app.replace("127.0.0.1", "2130706433"),
        app.replace("55433", "55432"),
        app.replace("55433", "055433"),
        app.replace("slacklogger_tde_test", "slacklogger_tde_dev"),
        format!("{app}?host=%2Ftmp"),
        format!("{app}?host=127.0.0.1"),
        format!("{app}?port=55433"),
        format!("{app}?dbname=slacklogger_tde_test"),
        format!("{app}?user=slacklogger_owner"),
        format!("{app}?options=-csearch_path=public"),
        format!("{app}#synthetic-fragment"),
    ] {
        assert!(
            pg17_options(owner, &invalid).is_none(),
            "unsafe application target accepted"
        );
        let invalid_owner = invalid.replace("slacklogger_app", "slacklogger_owner");
        assert!(
            pg17_options(&invalid_owner, app).is_none(),
            "unsafe owner target accepted"
        );
    }
    assert!(
        pg17_options(app, app).is_none(),
        "owner role must be separate"
    );
    assert!(
        pg17_options(owner, owner).is_none(),
        "app must not use owner role"
    );
}

#[test]
fn fresh_lane_opt_in_guard_is_read_only_and_explicit() {
    assert!(
        opted_in(Some("d0"), Some("1")),
        "explicit opt-in should be accepted"
    );
    for (mode, opt_in) in [
        (None, None),
        (Some("d0"), None),
        (None, Some("1")),
        (Some("D0"), Some("1")),
        (Some("production"), Some("1")),
        (Some("d0"), Some("true")),
        (Some("d0"), Some("0")),
    ] {
        assert!(
            !opted_in(mode, opt_in),
            "implicit or non-D0 opt-in accepted"
        );
    }
}

#[test]
fn private_network_route_guard_rejects_missing_or_non_loopback_data() {
    let dev =
        "Inter-| Receive | Transmit\n face | counters\n lo: 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0\n";
    let v4 = "Iface Destination Gateway Flags RefCnt Use Metric Mask MTU Window IRTT\nlo 0000007F 00000000 0001 0 0 0 000000FF 0 0 0\n";
    let v6 = "00000000000000000000000000000001 80 00000000000000000000000000000000 00 00000000000000000000000000000000 00000000 00000000 00000000 00000001 lo\n";
    assert!(
        loopback_interfaces(dev),
        "loopback interface fixture should pass"
    );
    assert!(
        loopback_ipv4_routes(v4),
        "loopback IPv4 fixture should pass"
    );
    assert!(
        loopback_ipv6_routes(v6),
        "loopback IPv6 fixture should pass"
    );
    assert!(
        !loopback_interfaces(&dev.replace(" lo:", " eth0:")),
        "external interface accepted"
    );
    assert!(!loopback_interfaces(""), "missing interfaces accepted");
    assert!(
        !loopback_ipv4_routes(&v4.replace("\nlo ", "\neth0 ")),
        "external IPv4 route accepted"
    );
    assert!(!loopback_ipv4_routes(""), "missing IPv4 header accepted");
    assert!(
        !loopback_ipv6_routes(&v6.replace(" lo", " eth0")),
        "external IPv6 route accepted"
    );
    assert!(
        !loopback_ipv6_routes("malformed"),
        "malformed IPv6 route accepted"
    );
}

#[test]
fn checked_in_original_fixtures_have_expected_shapes_versions_and_ordinals() {
    let mapping = fixture_mapping();
    for (input, seen, emitted) in [
        (DAILY, 3, 3),
        (MIXED, 8, 2),
        (EDITED, 1, 1),
        (OLDER, 1, 1),
        (TOMBSTONE, 1, 1),
        (TOMBSTONED, 1, 1),
        (ROLLBACK, 2, 2),
    ] {
        let batch = parse_original(input, &mapping);
        assert!(
            batch.report.coverage.records_seen == seen,
            "unexpected fixture record count"
        );
        assert!(
            batch.report.coverage.events_emitted == emitted,
            "unexpected fixture event count"
        );
        assert!(
            batch.report.source_file_sha256 == sha256(input),
            "fixture hash must cover original bytes"
        );
        if seen == emitted {
            let ids: Vec<_> = (0..emitted)
                .map(|ordinal| format!("offline:{}:{ordinal:08}", sha256(input)))
                .collect();
            assert!(
                batch.report.event_ids == ids,
                "original event ordinals changed"
            );
        }
        safe(batch.metadata(&mapping), "fixture metadata must validate");
    }
    let mixed = parse_original(MIXED, &mapping);
    assert!(
        mixed.report.coverage.records_held == 6,
        "mixed fixture must remain partial"
    );
    assert!(
        mixed.report.event_ids
            == vec![
                format!("offline:{}:00000000", sha256(MIXED)),
                format!("offline:{}:00000007", sha256(MIXED)),
            ],
        "held rows must not renumber emitted records"
    );
    let edited = parse_original(EDITED, &mapping);
    let older = parse_original(OLDER, &mapping);
    assert!(
        sha256(EDITED) != sha256(OLDER),
        "older snapshot must be a different original file"
    );
    assert!(
        edited.events[0].source.ts == older.events[0].source.ts,
        "snapshot natural key changed"
    );
    assert!(
        edited.events[0].source_version > older.events[0].source_version,
        "edit must be newer than original snapshot"
    );
    assert!(
        matches!(
            parse_original(TOMBSTONE, &mapping).events[0].change,
            Change::Delete
        ),
        "tombstone fixture must be a delete"
    );
}

/// Same public commit call as PgImportStore; no mocked persisted outcomes.
struct RealImportStore(PgStore);

#[async_trait]
impl ImportStore for RealImportStore {
    async fn commit_page(
        &mut self,
        page: IngestPage,
        metadata: ImportPageMetadata,
        scope: ImportScope,
        state: ImportSourcePageState,
        link: Option<ImportScopeLink>,
    ) -> Result<ImportCommitOutcome, StoreError> {
        self.0
            .ingest_import_page_scoped(page, metadata, scope, state, link)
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

struct TestDb {
    owner: PgPool,
    store: PgStore,
    mapping: ImportMapping,
    remapped: ImportMapping,
}

async fn require_unseeded(owner: &PgPool) {
    for table in UNSEEDED_TABLES {
        let exists: bool = safe(
            sqlx::query_scalar("SELECT to_regclass($1) IS NOT NULL")
                .bind(format!("public.{table}"))
                .fetch_one(owner)
                .await,
            "inspect fresh application schema",
        );
        if exists {
            // Identifiers come ONLY from the checked-in static whitelist above.
            let sql = format!("SELECT NOT EXISTS (SELECT 1 FROM public.{table})");
            let empty: bool = safe(
                sqlx::query_scalar(&sql).fetch_one(owner).await,
                "inspect unseeded lane",
            );
            assert!(
                empty,
                "fresh UNSEEDED lane required; existing data must not be reset"
            );
        }
    }
}

async fn open_fresh_test_db() -> TestDb {
    require_private_linux_network(); // Before reading URLs or connecting at all.
    let owner_url = safe(
        std::env::var("TEST_DATABASE_URL"),
        "dedicated owner test URL required",
    );
    let app_url = safe(
        std::env::var("TEST_APP_DATABASE_URL"),
        "dedicated app test URL required",
    );
    let (owner_options, app_options) = pg17_options(&owner_url, &app_url)
        .expect("exact isolated PG17 target and separate owner/app roles required");
    let owner = safe(
        PgPoolOptions::new()
            .max_connections(2)
            .acquire_timeout(Duration::from_secs(5))
            .connect_with(owner_options)
            .await,
        "connect only isolated owner test database",
    );
    let profile: bool = safe(
        sqlx::query_scalar(
            "SELECT current_database()::text='slacklogger_tde_test'
         AND current_user::text='slacklogger_owner' AND session_user::text='slacklogger_owner'
         AND current_setting('server_version_num')::int >= 170000
         AND current_setting('server_version_num')::int < 180000
         AND current_setting('default_table_access_method')='tde_heap'
         AND EXISTS (SELECT 1 FROM pg_extension WHERE extname='pg_tde')",
        )
        .fetch_one(&owner)
        .await,
        "check isolated PG17/TDE owner profile",
    );
    assert!(
        profile,
        "fresh lane must use PG17, pg_tde, and tde_heap by default"
    );
    let app = safe(
        PgPoolOptions::new()
            .max_connections(2)
            .acquire_timeout(Duration::from_secs(5))
            .connect_with(app_options)
            .await,
        "connect only isolated application test database",
    );
    let app_safe: bool = safe(sqlx::query_scalar(
        "SELECT current_database()::text='slacklogger_tde_test'
         AND current_user::text='slacklogger_app' AND session_user::text='slacklogger_app'
         AND NOT r.rolsuper AND NOT r.rolbypassrls
         AND NOT pg_has_role(current_user, 'slacklogger_owner', 'MEMBER')
         AND NOT EXISTS (SELECT 1 FROM pg_database d WHERE d.datname=current_database() AND d.datdba=r.oid)
         FROM pg_roles r WHERE r.rolname=current_user"
    ).fetch_one(&app).await, "check nonowner nonsuperuser nobypass application role");
    assert!(
        app_safe,
        "application role must not own/inherit owner or bypass policy"
    );
    require_unseeded(&owner).await; // No migration into preexisting application data.
    safe(
        PgStore::migrate(&owner).await,
        "migrate only fresh isolated test lane",
    );
    require_unseeded(&owner).await;
    for table in ["messages", "event_inbox", "import_page_reports"] {
        let encrypted: bool = safe(
            sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_class c
             JOIN pg_namespace n ON n.oid=c.relnamespace JOIN pg_am a ON a.oid=c.relam
             JOIN pg_roles r ON r.oid=c.relowner
             WHERE n.nspname='public' AND c.relname=$1 AND c.relkind='r'
             AND a.amname='tde_heap' AND r.rolname='slacklogger_owner')",
            )
            .bind(table)
            .fetch_one(&owner)
            .await,
            "check offline transaction table encryption/owner",
        );
        assert!(
            encrypted,
            "offline proof table must use tde_heap and migration owner"
        );
    }
    let owns_tables: bool = safe(
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace
         WHERE n.nspname='public' AND c.relkind IN ('r','p','S')
         AND c.relowner=(SELECT oid FROM pg_roles WHERE rolname=current_user))",
        )
        .fetch_one(&app)
        .await,
        "check application table nonownership",
    );
    assert!(
        !owns_tables,
        "application role must not own application tables"
    );
    let store = safe(
        PgStore::new(app, vec![0x64; 32]),
        "construct real app-role import store",
    );

    let workspace_id = Uuid::new_v4();
    let nonce = Uuid::new_v4().simple().to_string();
    let team_id = format!("T_SYN_OFFLINE_PG_{nonce}");
    let mapping = safe(
        ImportMapping::single(
            workspace_id,
            Uuid::new_v4(),
            team_id.clone(),
            format!("C_SYN_OFFLINE_PG_A_{nonce}"),
        ),
        "new explicit synthetic target A",
    );
    let remapped = safe(
        ImportMapping::single(
            workspace_id,
            Uuid::new_v4(),
            team_id,
            format!("C_SYN_OFFLINE_PG_B_{nonce}"),
        ),
        "new explicit synthetic target B",
    );
    let mut tx = safe(owner.begin().await, "begin fresh synthetic-only seed");
    safe(sqlx::query(
        "INSERT INTO workspaces(id,slack_team_id,display_name,state) VALUES($1,$2,$3,'enabled')"
    ).bind(workspace_id).bind(&mapping.team_id).bind("D0 offline PgStore regression")
        .execute(&mut *tx).await, "seed only new synthetic workspace");
    for target in [&mapping, &remapped] {
        safe(sqlx::query(
            "INSERT INTO channels(id,workspace_id,slack_channel_id,name,kind,archived,collected)
             VALUES($1,$2,$3,$4,'public',false,true)"
        ).bind(target.channel_id).bind(workspace_id).bind(&target.slack_channel_id)
            .bind("d0-offline-pgstore").execute(&mut *tx).await, "seed only new synthetic channel");
        safe(
            sqlx::query(
                "INSERT INTO collection_targets(workspace_id,channel_id,approved_scope,enabled)
             VALUES($1,$2,'messages',true)",
            )
            .bind(workspace_id)
            .bind(target.channel_id)
            .execute(&mut *tx)
            .await,
            "seed only new approved synthetic target",
        );
    }
    for user in ["U_SYN_OFFLINE", "B_SYN_OFFLINE"] {
        safe(
            sqlx::query(
                "INSERT INTO slack_users(workspace_id,slack_user_id,display_name,deleted)
             VALUES($1,$2,$3,false)",
            )
            .bind(workspace_id)
            .bind(user)
            .bind("D0 fabricated importer")
            .execute(&mut *tx)
            .await,
            "seed only new synthetic workspace authors",
        );
    }
    safe(tx.commit().await, "commit fresh synthetic seed");
    TestDb {
        owner,
        store,
        mapping,
        remapped,
    }
}

async fn import_original(
    importer: &mut RealImportStore,
    input: &[u8],
    mapping: &ImportMapping,
    observed_at: &str,
) -> Result<OfflineImportReport, ImportRunError> {
    run_offline_import(
        input,
        importer,
        &ImportParser::default(),
        mapping,
        provenance(observed_at),
        OfflineImportOptions::default(),
    )
    .await
}

async fn message_count(db: &TestDb, mapping: &ImportMapping) -> i64 {
    safe(
        sqlx::query_scalar("SELECT count(*) FROM messages WHERE workspace_id=$1 AND channel_id=$2")
            .bind(mapping.workspace_id)
            .bind(mapping.channel_id)
            .fetch_one(db.store.pool())
            .await,
        "count scoped synthetic natural-key messages",
    )
}

async fn verify_persisted_import(
    db: &TestDb,
    input: &[u8],
    mapping: &ImportMapping,
    report: &OfflineImportReport,
) -> Uuid {
    let batch = parse_original(input, mapping);
    let expected = safe(batch.metadata(mapping), "expected original import metadata");
    assert!(
        report.input_bytes == input.len() as u64
            && report.pages_committed == 1
            && report.records_seen == expected.records_seen
            && report.events_emitted == expected.events_emitted
            && report.records_held == expected.records_held,
        "returned original-file counts differ from persisted parser coverage"
    );
    let outcome_count = report.ingest.applied
        + report.ingest.duplicate
        + report.ingest.stale
        + report.ingest.tombstoned
        + report.ingest.uncertain;
    assert!(
        outcome_count == expected.events_emitted,
        "real store must classify each emitted event once"
    );
    let identity = safe(
        offline_import_identity(
            input,
            &ImportParser::default(),
            mapping,
            SourceKind::Import,
            OfflineImportOptions::default(),
        ),
        "expected bounded original identity",
    );
    assert!(
        report.identity == identity,
        "returned original identity changed"
    );
    assert!(
        identity.source_file_sha256 == sha256(input),
        "hash must cover exact original bytes"
    );
    let row = safe(
        sqlx::query(
            "SELECT id,checkpoint_key,source_file_sha256,parser_revision,source_kind,
         records_seen,events_emitted,records_held,event_ids,held_by_reason,complete,partial
         FROM import_page_reports WHERE workspace_id=$1 AND channel_id=$2
         AND source_kind='import' AND source_file_sha256=$3 AND parser_revision=$4",
        )
        .bind(mapping.workspace_id)
        .bind(mapping.channel_id)
        .bind(&identity.source_file_sha256)
        .bind(&identity.parser_revision)
        .fetch_one(db.store.pool())
        .await,
        "read metadata-only persisted original-file audit",
    );
    let report_id: Uuid = safe(row.try_get("id"), "read audit identifier");
    let key: String = safe(row.try_get("checkpoint_key"), "read audit scope key");
    let hash: String = safe(row.try_get("source_file_sha256"), "read original-file hash");
    let revision: String = safe(row.try_get("parser_revision"), "read parser revision");
    let kind: String = safe(row.try_get("source_kind"), "read audit source kind");
    assert!(
        key == identity.checkpoint_key
            && hash == identity.source_file_sha256
            && revision == identity.parser_revision
            && kind == "import",
        "immutable audit identity differs"
    );
    for (field, count) in [
        ("records_seen", expected.records_seen),
        ("events_emitted", expected.events_emitted),
        ("records_held", expected.records_held),
    ] {
        let actual: i64 = safe(row.try_get(field), "read audit count");
        assert!(
            u64::try_from(actual).ok() == Some(count),
            "persisted parser count differs"
        );
    }
    let ids: Value = safe(row.try_get("event_ids"), "read audit event identifiers");
    let ids: Vec<String> = safe(
        serde_json::from_value(ids),
        "decode metadata event identifiers",
    );
    let reasons: Value = safe(row.try_get("held_by_reason"), "read audit hold counts");
    let reasons: BTreeMap<String, u64> =
        safe(serde_json::from_value(reasons), "decode fixed hold counts");
    let complete: bool = safe(row.try_get("complete"), "read parser complete flag");
    let partial: bool = safe(row.try_get("partial"), "read parser partial flag");
    assert!(
        ids == expected.event_ids && reasons == expected.held_by_reason,
        "stored ordinals or hold counts differ"
    );
    // Audit flags are parser coverage; store uncertainty belongs to scope coverage.
    assert!(
        complete == expected.complete && partial == expected.partial,
        "parser audit coverage changed"
    );
    let held = safe(sqlx::query(
        "SELECT record_index,event_id,reason FROM import_held_records WHERE report_id=$1 ORDER BY record_index"
    ).bind(report_id).fetch_all(db.store.pool()).await, "read metadata-only held ordinals");
    let held: Vec<ImportHeldRecord> = held
        .into_iter()
        .map(|row| ImportHeldRecord {
            record_index: safe(
                u64::try_from(safe(
                    row.try_get::<i64, _>("record_index"),
                    "read held ordinal",
                )),
                "nonnegative held ordinal",
            ),
            event_id: safe(row.try_get("event_id"), "read optional held identifier"),
            reason: safe(row.try_get("reason"), "read fixed held reason"),
        })
        .collect();
    assert!(
        held == expected.held_records,
        "stored held ordinals or fixed reasons differ"
    );
    let inbox_ids: Vec<String> = safe(sqlx::query_scalar(
        "SELECT event_id FROM event_inbox WHERE workspace_id=$1 AND event_id=ANY($2) ORDER BY event_id"
    ).bind(mapping.workspace_id).bind(&expected.event_ids).fetch_all(db.store.pool()).await,
        "read original event identities from real inbox");
    let mut ordered_ids = expected.event_ids.clone();
    ordered_ids.sort();
    assert!(
        inbox_ids == ordered_ids,
        "inbox identity must preserve original SHA and ordinal"
    );
    let page = safe(
        sqlx::query(
            "SELECT p.applied,p.duplicate,p.stale,p.tombstoned,p.uncertain,p.source_cursor,
         p.next_cursor,p.enumeration_complete,p.source_limited,p.parser_partial
         FROM import_scope_pages p JOIN import_scopes s ON s.id=p.scope_id
         WHERE s.workspace_id=$1 AND s.channel_id=$2 AND s.scope_key=$3 AND p.report_id=$4",
        )
        .bind(mapping.workspace_id)
        .bind(mapping.channel_id)
        .bind(&identity.checkpoint_key)
        .bind(report_id)
        .fetch_one(db.store.pool())
        .await,
        "read real committed page outcome",
    );
    for (field, count) in [
        ("applied", report.ingest.applied),
        ("duplicate", report.ingest.duplicate),
        ("stale", report.ingest.stale),
        ("tombstoned", report.ingest.tombstoned),
        ("uncertain", report.ingest.uncertain),
    ] {
        let actual: i64 = safe(page.try_get(field), "read persisted ingest outcome count");
        assert!(
            u64::try_from(actual).ok() == Some(count),
            "real committed page outcome differs"
        );
    }
    let source_cursor: String = safe(
        page.try_get("source_cursor"),
        "read offline source cursor marker",
    );
    let next_cursor: Option<String> =
        safe(page.try_get("next_cursor"), "read offline terminal cursor");
    let ended: bool = safe(
        page.try_get("enumeration_complete"),
        "read file enumeration coverage",
    );
    let limited: bool = safe(
        page.try_get("source_limited"),
        "read file source limit flag",
    );
    let parser_partial: bool = safe(
        page.try_get("parser_partial"),
        "read persisted parser partial flag",
    );
    assert!(
        source_cursor.is_empty()
            && next_cursor.is_none()
            && ended
            && !limited
            && parser_partial == expected.partial,
        "offline file/page association differs"
    );
    let status = safe(
        db.store
            .load_import_scope_status(
                mapping.workspace_id,
                mapping.channel_id,
                &identity.checkpoint_key,
                false,
            )
            .await,
        "read persisted aggregate scope coverage",
    );
    assert!(
        status.scope_count == 1
            && status.report_count == 1
            && status.enumeration_complete
            && !status.source_limited
            && status.unavailable_threads == 0,
        "single-file scope aggregate differs"
    );
    assert!(
        status.records_held == expected.records_held && status.uncertain == report.ingest.uncertain,
        "scope hold or uncertainty counts differ"
    );
    assert!(
        status.partial == report.partial && report.complete == !status.partial,
        "terminal checkpoint must not hide held/uncertain scope coverage"
    );
    let checkpoint = safe(
        db.store
            .load_import_checkpoint(
                mapping.workspace_id,
                mapping.channel_id,
                &identity.checkpoint_key,
            )
            .await,
        "read real original-file checkpoint",
    );
    // Current adapter marks EOF checkpoints Complete even when scope is partial.
    assert!(
        checkpoint.state == ImportCheckpointState::Complete && checkpoint.next_cursor.is_none(),
        "original file must have exactly its own terminal checkpoint"
    );
    report_id
}

async fn assert_edit_survives(db: &TestDb) {
    let edited = parse_original(EDITED, &db.mapping);
    let event = &edited.events[0];
    let Change::Upsert { text, .. } = &event.change else {
        panic!("edited fixture must be an upsert");
    };
    // Return only a boolean: a failed assertion never formats stored body data.
    let preserved: bool = safe(
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM messages WHERE workspace_id=$1 AND channel_id=$2
         AND source_ts=$3 AND content_version=$4 AND body_text=$5 AND state='visible')",
        )
        .bind(db.mapping.workspace_id)
        .bind(db.mapping.channel_id)
        .bind(event.source.ts.as_str())
        .bind(event.source_version.as_str())
        .bind(text)
        .fetch_one(db.store.pool())
        .await,
        "check edited body/version without returning body data",
    );
    assert!(
        preserved,
        "older different-file snapshot rolled back the edited message"
    );
}

async fn checkpoint_snapshot(db: &TestDb, key: &str) -> Value {
    safe(sqlx::query_scalar(
        "SELECT jsonb_build_object('state',state,'cursor',next_cursor,'boundary',committed_boundary,
         'updated_at',updated_at) FROM ingest_checkpoints
         WHERE workspace_id=$1 AND channel_id=$2 AND checkpoint_key=$3"
    ).bind(db.mapping.workspace_id).bind(db.mapping.channel_id).bind(key)
        .fetch_one(db.store.pool()).await, "read metadata-only checkpoint snapshot")
}

async fn transaction_counts(db: &TestDb) -> Vec<i64> {
    let mut counts = Vec::new();
    for table in [
        "messages",
        "event_inbox",
        "jobs",
        "import_page_reports",
        "import_scopes",
        "ingest_checkpoints",
    ] {
        let sql = format!("SELECT count(*) FROM public.{table} WHERE workspace_id=$1");
        counts.push(safe(
            sqlx::query_scalar(&sql)
                .bind(db.mapping.workspace_id)
                .fetch_one(db.store.pool())
                .await,
            "count only test-owned transaction rows",
        ));
    }
    let pages: i64 = safe(sqlx::query_scalar(
        "SELECT count(*) FROM import_scope_pages p JOIN import_scopes s ON s.id=p.scope_id WHERE s.workspace_id=$1"
    ).bind(db.mapping.workspace_id).fetch_one(db.store.pool()).await, "count test-owned scope pages");
    counts.push(pages);
    counts
}

async fn install_owned_audit_fault(db: &TestDb, source_sha: &str) -> String {
    assert!(
        source_sha.len() == 64
            && source_sha
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
        "fault selector must be an original SHA digest"
    );
    let name = format!("offline_pgstore_fault_{}", Uuid::new_v4().simple());
    // DDL identifiers/selectors are solely generated UUIDs and checked SHA hex,
    // never user input. No CREATE OR REPLACE and no general-purpose trigger.
    let function = format!(
        "CREATE FUNCTION public.{name}() RETURNS trigger LANGUAGE plpgsql AS $offline_pgstore$
         BEGIN RAISE EXCEPTION 'D0 offline audit transaction fault' USING ERRCODE='23514';
         RETURN NEW; END; $offline_pgstore$"
    );
    safe(
        sqlx::query(&function).execute(&db.owner).await,
        "install only owned fresh-lane fault function",
    );
    let trigger = format!(
        "CREATE TRIGGER {name} BEFORE INSERT ON public.import_page_reports FOR EACH ROW
         WHEN (NEW.workspace_id='{}'::uuid AND NEW.source_file_sha256='{source_sha}')
         EXECUTE FUNCTION public.{name}()",
        db.mapping.workspace_id
    );
    safe(
        sqlx::query(&trigger).execute(&db.owner).await,
        "install only owned original-file audit fault trigger",
    );
    let installed: bool = safe(
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_trigger t JOIN pg_proc p ON p.oid=t.tgfoid
         JOIN pg_namespace n ON n.oid=p.pronamespace
         WHERE t.tgrelid='public.import_page_reports'::regclass AND t.tgname=$1
         AND NOT t.tgisinternal AND n.nspname='public' AND p.proname=$1
         AND p.proowner=(SELECT oid FROM pg_roles WHERE rolname=current_user))",
        )
        .bind(&name)
        .fetch_one(&db.owner)
        .await,
        "verify only owned fresh-lane fault trigger",
    );
    assert!(
        installed,
        "expected test-owned audit trigger was not installed"
    );
    name
}

async fn remove_owned_audit_fault(db: &TestDb, name: &str) {
    assert!(
        name.starts_with("offline_pgstore_fault_")
            && name
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_'),
        "owned trigger identity required"
    );
    let sql = format!("DROP TRIGGER {name} ON public.import_page_reports");
    safe(
        sqlx::query(&sql).execute(&db.owner).await,
        "remove only this test-owned fault trigger",
    );
    let removed: bool = safe(
        sqlx::query_scalar(
            "SELECT NOT EXISTS (SELECT 1 FROM pg_trigger
         WHERE tgrelid='public.import_page_reports'::regclass AND tgname=$1)",
        )
        .bind(name)
        .fetch_one(&db.owner)
        .await,
        "verify owned trigger removal",
    );
    assert!(removed, "test-owned fault trigger was not removed");
    // The inert owned function and all synthetic data are deliberately retained.
}

#[tokio::test]
#[ignore = "requires NEW UNSEEDED private-network PG17/pg_tde lane; sole WSL operator only"]
async fn public_offline_runner_pgstore_atomic_replay_versions_and_coverage() {
    let db = open_fresh_test_db().await;
    let mut importer = RealImportStore(db.store.clone());

    let first = safe(
        import_original(&mut importer, DAILY, &db.mapping, "2026-10-02T00:00:00Z").await,
        "commit original daily file through real PgStore",
    );
    assert!(
        first.complete && first.ingest.applied == 3 && first.ingest.uncertain == 0,
        "fresh daily original must apply exactly three valid events"
    );
    let first_audit = verify_persisted_import(&db, DAILY, &db.mapping, &first).await;
    assert!(
        message_count(&db, &db.mapping).await == 3,
        "daily natural keys multiplied"
    );
    let replay = safe(
        import_original(&mut importer, DAILY, &db.mapping, "2099-01-01T00:00:00Z").await,
        "replay exact original bytes through real PgStore",
    );
    assert!(
        replay.identity == first.identity
            && replay.ingest.duplicate == 3
            && replay.ingest.applied == 0
            && replay.complete,
        "exact replay must retain identity and deduplicate in the real inbox"
    );
    let replay_audit = verify_persisted_import(&db, DAILY, &db.mapping, &replay).await;
    assert!(
        first_audit == replay_audit,
        "exact replay multiplied durable original-file audit"
    );
    assert!(
        message_count(&db, &db.mapping).await == 3,
        "exact replay grew natural-key messages"
    );

    let edited = safe(
        import_original(&mut importer, EDITED, &db.mapping, "2026-10-02T00:00:00Z").await,
        "commit edited snapshot through real PgStore",
    );
    assert!(
        edited.ingest.applied == 1 && edited.complete,
        "edited snapshot must apply"
    );
    verify_persisted_import(&db, EDITED, &db.mapping, &edited).await;
    assert_edit_survives(&db).await;
    let older = safe(
        import_original(&mut importer, OLDER, &db.mapping, "2099-01-01T00:00:00Z").await,
        "commit older DIFFERENT original file through real PgStore",
    );
    assert!(
        older.identity.source_file_sha256 != edited.identity.source_file_sha256
            && older.identity.checkpoint_key != edited.identity.checkpoint_key,
        "different snapshot file must not reuse original identity"
    );
    assert!(
        older.ingest.stale == 1 && older.ingest.applied == 0 && older.complete,
        "later observation must not make older source data a newer version"
    );
    verify_persisted_import(&db, OLDER, &db.mapping, &older).await;
    assert_edit_survives(&db).await;
    assert!(
        message_count(&db, &db.mapping).await == 4,
        "older snapshot multiplied its natural key"
    );

    // Use an unseen message key: parser deletion version is deleted_ts, not
    // event_ts. Deletion-after-newer-edit ordering is not claimed by this case.
    let deletion = safe(
        import_original(
            &mut importer,
            TOMBSTONE,
            &db.mapping,
            "2026-10-02T00:00:00Z",
        )
        .await,
        "commit original tombstone through real PgStore",
    );
    assert!(
        deletion.ingest.applied == 1 && deletion.complete,
        "new tombstone must apply"
    );
    verify_persisted_import(&db, TOMBSTONE, &db.mapping, &deletion).await;
    let late = safe(
        import_original(
            &mut importer,
            TOMBSTONED,
            &db.mapping,
            "2099-01-01T00:00:00Z",
        )
        .await,
        "commit old snapshot after real tombstone",
    );
    assert!(
        late.ingest.tombstoned == 1 && late.ingest.applied == 0 && late.complete,
        "old snapshot must not resurrect a tombstoned natural key"
    );
    verify_persisted_import(&db, TOMBSTONED, &db.mapping, &late).await;
    let deleted_ts = parse_original(TOMBSTONE, &db.mapping).events[0]
        .source
        .ts
        .as_str()
        .to_owned();
    let sticky: bool = safe(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM deletion_tombstones WHERE workspace_id=$1 AND channel_id=$2 AND source_ts=$3)
         AND NOT EXISTS (SELECT 1 FROM messages WHERE workspace_id=$1 AND channel_id=$2 AND source_ts=$3)"
    ).bind(db.mapping.workspace_id).bind(db.mapping.channel_id).bind(deleted_ts)
        .fetch_one(db.store.pool()).await, "check sticky tombstone without body reads");
    assert!(
        sticky,
        "old snapshot created a message behind the tombstone"
    );

    let mixed = safe(
        import_original(&mut importer, MIXED, &db.mapping, "2026-10-02T00:00:00Z").await,
        "commit mixed valid and held original file",
    );
    assert!(
        mixed.partial && !mixed.complete && mixed.ingest.applied == 2 && mixed.records_held == 6,
        "valid rows may commit but held rows must retain partial coverage"
    );
    assert!(
        mixed.held_by_reason
            == BTreeMap::from([
                (HoldReason::UnknownSubtype, 1),
                (HoldReason::MissingIdentifier, 1),
                (HoldReason::InvalidFileMetadata, 1),
                (HoldReason::InvalidTimestamp, 1),
                (HoldReason::DisallowedChannel, 1),
                (HoldReason::UnsupportedShape, 1),
            ]),
        "mixed held reasons must remain fixed metadata counts"
    );
    verify_persisted_import(&db, MIXED, &db.mapping, &mixed).await;
    assert!(
        message_count(&db, &db.mapping).await == 6,
        "mixed valid natural keys differ"
    );

    let remapped = safe(
        import_original(&mut importer, DAILY, &db.remapped, "2026-10-02T00:00:00Z").await,
        "commit same original file under a different explicitly approved target",
    );
    assert!(
        remapped.identity.checkpoint_key != first.identity.checkpoint_key
            && remapped.identity.source_file_sha256 == first.identity.source_file_sha256,
        "changed target must segregate scope without relabeling original SHA"
    );
    assert!(
        remapped.ingest.uncertain == 3
            && remapped.ingest.applied == 0
            && remapped.partial
            && !remapped.complete,
        "workspace-wide inbox identity collisions must not be falsely complete"
    );
    verify_persisted_import(&db, DAILY, &db.remapped, &remapped).await;
    assert!(
        message_count(&db, &db.remapped).await == 0,
        "uncertain remap wrote new natural keys"
    );
    assert!(
        message_count(&db, &db.mapping).await == 6,
        "remap changed original target's message count"
    );

    let identity = safe(
        offline_import_identity(
            ROLLBACK,
            &ImportParser::default(),
            &db.mapping,
            SourceKind::Import,
            OfflineImportOptions::default(),
        ),
        "derive original failure/retry identity",
    );
    let before = transaction_counts(&db).await;
    let previous_checkpoint = checkpoint_snapshot(&db, &first.identity.checkpoint_key).await;
    let fault = install_owned_audit_fault(&db, &identity.source_file_sha256).await;
    // The real adapter inserts events/messages/jobs and the checkpoint before
    // its audit insert. A database exception here must roll the whole page back.
    let failed =
        import_original(&mut importer, ROLLBACK, &db.mapping, "2026-10-02T00:00:00Z").await;
    assert!(
        matches!(failed, Err(ImportRunError::Store(StoreError::Archive(_)))),
        "owned audit trigger must fail at the real database transaction boundary"
    );
    assert!(
        transaction_counts(&db).await == before,
        "failed page left events/messages/jobs/audit/checkpoint rows"
    );
    assert!(
        checkpoint_snapshot(&db, &first.identity.checkpoint_key).await == previous_checkpoint,
        "failed page mutated an already committed checkpoint"
    );
    let absent: bool = safe(sqlx::query_scalar(
        "SELECT NOT EXISTS (SELECT 1 FROM ingest_checkpoints WHERE workspace_id=$1 AND channel_id=$2 AND checkpoint_key=$3)
         AND NOT EXISTS (SELECT 1 FROM import_scopes WHERE workspace_id=$1 AND channel_id=$2 AND scope_key=$3)
         AND NOT EXISTS (SELECT 1 FROM import_page_reports WHERE workspace_id=$1 AND channel_id=$2 AND source_file_sha256=$4)"
    ).bind(db.mapping.workspace_id).bind(db.mapping.channel_id).bind(&identity.checkpoint_key)
        .bind(&identity.source_file_sha256).fetch_one(db.store.pool()).await,
        "check failed original file has no durable page/checkpoint/audit");
    assert!(
        absent,
        "failed original file advanced durable scope or checkpoint"
    );
    let rollback_batch = parse_original(ROLLBACK, &db.mapping);
    let rollback_ts: Vec<_> = rollback_batch
        .events
        .iter()
        .map(|event| event.source.ts.as_str().to_owned())
        .collect();
    let no_events: bool = safe(sqlx::query_scalar(
        "SELECT NOT EXISTS (SELECT 1 FROM event_inbox WHERE workspace_id=$1 AND event_id=ANY($2))
         AND NOT EXISTS (SELECT 1 FROM messages WHERE workspace_id=$1 AND channel_id=$3 AND source_ts=ANY($4))"
    ).bind(db.mapping.workspace_id).bind(&rollback_batch.report.event_ids)
        .bind(db.mapping.channel_id).bind(rollback_ts).fetch_one(db.store.pool()).await,
        "verify rollback left neither original event IDs nor new natural keys");
    assert!(no_events, "failed original file left event or message rows");
    remove_owned_audit_fault(&db, &fault).await;
    let retry = safe(
        import_original(&mut importer, ROLLBACK, &db.mapping, "2026-10-02T00:00:00Z").await,
        "retry identical original API-envelope bytes after removing only owned fault trigger",
    );
    assert!(
        retry.identity == identity
            && retry.ingest.applied == 2
            && retry.ingest.duplicate == 0
            && retry.complete,
        "same-byte retry changed identity or saw partial failed-page persistence"
    );
    verify_persisted_import(&db, ROLLBACK, &db.mapping, &retry).await;
    assert!(
        message_count(&db, &db.mapping).await == 8,
        "successful retry must apply both original records once"
    );

    db.store.pool().close().await;
    db.owner.close().await;
    // No deletes/resets, workers, external Slack, API/CLI processes, or service
    // operations. Retain all test data and the inert owned fault function.
}
