//! End-to-end coverage for the fixed synthetic encrypted-file lifecycle.
//!
//! This test intentionally uses the owner URL only for migration/reset and the
//! application URL for the store operation and CLI child processes.  The
//! child environment is constructed from scratch so migration/test URLs and
//! the parent process environment are never inherited by the application.

use std::{
    env,
    fs::{self, OpenOptions},
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, Output},
};

use age::secrecy::ExposeSecret;
use archive_adapters::PgStore;
use archive_core::{
    ApplyOutcome, Change, IngestEvent, SlackTs, SourceKey, SourceKind, SyntheticFixture,
};
use sqlx::{PgPool, postgres::PgPoolOptions};
use uuid::Uuid;

#[path = "../../../tests/support/db_guard.rs"]
mod db_guard;

const CURSOR_KEY: [u8; 32] = [0x42; 32];
const SYNTHETIC_FILE_ID: &str = "F_SYN_001";
const SYNTHETIC_FILE_SOURCE_TS: &str = "1700000004.000001";
const SYNTHETIC_FILE_OBJECT_ID: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaac";

struct TemporaryFixturePaths {
    root: PathBuf,
    object_root: PathBuf,
    identity_file: PathBuf,
    token_dir: PathBuf,
}

impl TemporaryFixturePaths {
    fn create() -> Self {
        let base = env::temp_dir()
            .canonicalize()
            .expect("canonical temporary directory")
            .join(format!("slacklogger-cli-{}", Uuid::new_v4()));
        fs::create_dir(&base).expect("temporary fixture root");
        set_private_dir(&base);

        let object_root = base.join("objects");
        let identity_dir = base.join("identity");
        let token_dir = base.join("sessions");
        for directory in [&object_root, &identity_dir, &token_dir] {
            fs::create_dir(directory).expect("temporary fixture directory");
            set_private_dir(directory);
        }

        let identity_file = identity_dir.join("synthetic.agekey");
        let identity = age::x25519::Identity::generate();
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&identity_file)
            .expect("synthetic identity file");
        file.write_all(identity.to_string().expose_secret().as_bytes())
            .expect("write synthetic identity");
        file.write_all(b"\n").expect("terminate synthetic identity");
        file.sync_all().expect("sync synthetic identity");
        fs::set_permissions(&identity_file, fs::Permissions::from_mode(0o600))
            .expect("identity file mode");

        let root = fs::canonicalize(&base).expect("canonical fixture root");
        let object_root = fs::canonicalize(object_root).expect("canonical object root");
        let identity_file = fs::canonicalize(identity_file).expect("canonical identity file");
        let token_dir = fs::canonicalize(token_dir).expect("canonical session directory");
        assert_eq!(
            root.metadata()
                .expect("fixture metadata")
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            identity_file
                .metadata()
                .expect("identity metadata")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        Self {
            root,
            object_root,
            identity_file,
            token_dir,
        }
    }

    fn object_path(&self, workspace_id: Uuid, object_id: Uuid) -> PathBuf {
        let name = object_id.to_string();
        self.object_root
            .join(workspace_id.to_string())
            .join(&name[..2])
            .join(format!("{name}.age"))
    }
}

impl Drop for TemporaryFixturePaths {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn set_private_dir(path: &Path) {
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).expect("private directory mode");
}

fn cli_command(paths: &TemporaryFixturePaths, app_url: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_slacklogger"));
    command.env_clear();
    command
        .env("DATABASE_URL", app_url)
        .env("CURSOR_SIGNING_KEY", hex_key())
        .env("SLACKLOGGER_MODE", "d0")
        .env("SLACKLOGGER_OBJECT_ROOT", &paths.object_root)
        .env("SLACKLOGGER_OBJECT_IDENTITY_FILE", &paths.identity_file)
        .env("SLACKLOGGER_TOKEN_DIR", &paths.token_dir);
    command
}

fn hex_key() -> String {
    "42".repeat(32)
}

fn run_cli(paths: &TemporaryFixturePaths, app_url: &str, args: &[&str]) -> Output {
    let output = cli_command(paths, app_url)
        .args(args)
        .output()
        .expect("run synthetic CLI command");
    assert!(
        output.status.success(),
        "synthetic CLI command failed with a nonzero status"
    );
    output
}

async fn reset_fixed_fixture(owner: &PgPool, fixture: &SyntheticFixture) {
    // The ledger refuses removal for every role. This disposable database
    // alone drops the fixed fixture's rows so its object can be stored again.
    let mut tx = owner.begin().await.expect("begin synthetic ledger reset");
    sqlx::query("ALTER TABLE file_objects DISABLE TRIGGER file_objects_row_guard")
        .execute(&mut *tx)
        .await
        .expect("disable ledger guard for synthetic reset");
    sqlx::query("DELETE FROM file_objects WHERE workspace_id IN ($1, $2)")
        .bind(fixture.workspace_a)
        .bind(fixture.workspace_b)
        .execute(&mut *tx)
        .await
        .expect("reset synthetic ledger rows");
    sqlx::query("ALTER TABLE file_objects ENABLE TRIGGER file_objects_row_guard")
        .execute(&mut *tx)
        .await
        .expect("re-enable ledger guard");
    tx.commit().await.expect("commit synthetic ledger reset");
    sqlx::query(
        "DELETE FROM message_files
         WHERE message_id IN (
             SELECT id FROM messages WHERE workspace_id IN ($1, $2)
         )
            OR file_id IN (
             SELECT id FROM files WHERE workspace_id IN ($1, $2)
         )",
    )
    .bind(fixture.workspace_a)
    .bind(fixture.workspace_b)
    .execute(owner)
    .await
    .expect("reset synthetic message-file links");
    sqlx::query(
        "DELETE FROM file_object_retirements
         WHERE file_id IN (
             SELECT id FROM files WHERE workspace_id IN ($1, $2)
         )",
    )
    .bind(fixture.workspace_a)
    .bind(fixture.workspace_b)
    .execute(owner)
    .await
    .expect("reset synthetic retirement rows");
    sqlx::query(
        "DELETE FROM file_object_uuid_registry
         WHERE workspace_id IN ($1, $2)",
    )
    .bind(fixture.workspace_a)
    .bind(fixture.workspace_b)
    .execute(owner)
    .await
    .expect("reset synthetic retired UUID registry");
    sqlx::query("DELETE FROM messages WHERE workspace_id IN ($1, $2)")
        .bind(fixture.workspace_a)
        .bind(fixture.workspace_b)
        .execute(owner)
        .await
        .expect("reset synthetic messages");
    sqlx::query("DELETE FROM files WHERE workspace_id IN ($1, $2)")
        .bind(fixture.workspace_a)
        .bind(fixture.workspace_b)
        .execute(owner)
        .await
        .expect("reset synthetic files");
    sqlx::query("DELETE FROM workspaces WHERE id IN ($1, $2)")
        .bind(fixture.workspace_a)
        .bind(fixture.workspace_b)
        .execute(owner)
        .await
        .expect("reset synthetic workspaces");
    sqlx::query("DELETE FROM principals WHERE id IN ($1, $2)")
        .bind(fixture.principal_a)
        .bind(fixture.principal_b)
        .execute(owner)
        .await
        .expect("reset synthetic principals");
}

fn fixed_delete_event(fixture: &SyntheticFixture) -> IngestEvent {
    IngestEvent {
        workspace_id: fixture.workspace_a,
        event_id: "evt-cli-delete-fixed-file".to_owned(),
        source: SourceKey {
            team_id: "T_SYN_A".to_owned(),
            channel_id: "C_SYN_A".to_owned(),
            ts: SlackTs::parse(SYNTHETIC_FILE_SOURCE_TS).expect("fixed source timestamp"),
        },
        source_kind: SourceKind::Event,
        source_version: SlackTs::parse("1700000004.000002").expect("fixed delete version"),
        change: Change::Delete,
    }
}

async fn assert_final_purge_state(owner: &PgPool, fixture: &SyntheticFixture) {
    let retirement_count: i64 = sqlx::query_scalar(
        "SELECT count(*)
         FROM file_object_retirements r
         JOIN files f ON f.id = r.file_id
         WHERE f.workspace_id = $1 AND f.slack_file_id = $2",
    )
    .bind(fixture.workspace_a)
    .bind(SYNTHETIC_FILE_ID)
    .fetch_one(owner)
    .await
    .expect("read final retirement count");
    assert_eq!(retirement_count, 0);

    let purge_state: String = sqlx::query_scalar(
        "SELECT purge_state FROM deletion_tombstones
         WHERE workspace_id = $1 AND channel_id = $2 AND source_ts = $3",
    )
    .bind(fixture.workspace_a)
    .bind(fixture.channel_a)
    .bind(SYNTHETIC_FILE_SOURCE_TS)
    .fetch_one(owner)
    .await
    .expect("read final tombstone state");
    assert_eq!(purge_state, "completed");
}

#[ignore = "requires dedicated synthetic PostgreSQL and local object root"]
#[tokio::test]
async fn encrypted_fixture_cli_drains_retirement_and_completes_purge() {
    let owner_url =
        env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL must identify the migration owner");
    let app_url = env::var("TEST_APP_DATABASE_URL")
        .expect("TEST_APP_DATABASE_URL must identify the app role");
    db_guard::assert_dedicated_test_databases(&owner_url, &app_url);

    let owner = PgPoolOptions::new()
        .max_connections(4)
        .connect(&owner_url)
        .await
        .expect("connect synthetic owner database");
    PgStore::migrate(&owner)
        .await
        .expect("migrate synthetic test database");
    let fixture = archive_core::synthetic_fixture();
    reset_fixed_fixture(&owner, &fixture).await;
    // The D0 file worker records its object in the ledger with the app role.
    sqlx::query(
        "GRANT INSERT, UPDATE (hold_reason, verified_at) ON file_objects TO slacklogger_app",
    )
    .execute(&owner)
    .await
    .expect("grant synthetic ledger writes");

    let paths = TemporaryFixturePaths::create();
    let first_seed = run_cli(&paths, &app_url, &["seed-demo"]);
    assert!(
        String::from_utf8_lossy(&first_seed.stdout).contains("seed-demo: two synthetic workspaces")
    );
    let first_file_seed = run_cli(&paths, &app_url, &["seed-encrypted-file-fixture"]);
    assert!(
        String::from_utf8_lossy(&first_file_seed.stdout)
            .contains("seed-encrypted-file-fixture: ready")
    );
    let second_file_seed = run_cli(&paths, &app_url, &["seed-encrypted-file-fixture"]);
    assert!(
        String::from_utf8_lossy(&second_file_seed.stdout)
            .contains("seed-encrypted-file-fixture: ready (idempotent)")
    );

    let object_id = Uuid::parse_str(SYNTHETIC_FILE_OBJECT_ID).expect("fixed object UUID");
    let object_path = paths.object_path(fixture.workspace_a, object_id);
    assert!(object_path.is_file());

    let app_pool = PgPoolOptions::new()
        .max_connections(4)
        .connect(&app_url)
        .await
        .expect("connect synthetic app database");
    let store = PgStore::new(app_pool, CURSOR_KEY.to_vec()).expect("construct app store");
    assert_eq!(
        store
            .apply_event(fixed_delete_event(&fixture))
            .await
            .expect("apply fixed synthetic delete"),
        ApplyOutcome::Applied
    );
    drop(store);

    let first_worker = run_cli(&paths, &app_url, &["worker", "--once"]);
    let first_worker_deferred = {
        let stdout = String::from_utf8_lossy(&first_worker.stdout);
        stdout.contains("worker: purge deferred until external object deletion is acknowledged")
    };
    let first_worker_embedding = {
        let stdout = String::from_utf8_lossy(&first_worker.stdout);
        stdout.contains("worker: empty embedding source was closed")
            || stdout.contains("worker: stale or deleted embedding source was closed")
    };
    let deferred = if first_worker_deferred {
        first_worker
    } else {
        // The fixture upsert also queues one embedding job.  A D0 worker may
        // close that now-stale job before it reaches the purge job, so drive
        // the same bounded worker command once more without treating that
        // expected obsolete transition as a failure.
        assert!(first_worker_embedding);
        run_cli(&paths, &app_url, &["worker", "--once"])
    };
    assert!(
        String::from_utf8_lossy(&deferred.stdout)
            .contains("worker: purge deferred until external object deletion is acknowledged")
    );
    let drained = run_cli(&paths, &app_url, &["purge-encrypted-file-fixture-objects"]);
    assert!(String::from_utf8_lossy(&drained.stdout).contains(
        "purge-encrypted-file-fixture-objects: selected=1 deleted=1 missing=0 acknowledged=1 skipped_current=0 failed=0"
    ));
    assert!(!object_path.exists());

    let completed = run_cli(&paths, &app_url, &["worker", "--once"]);
    assert!(String::from_utf8_lossy(&completed.stdout).contains("worker: purge completed"));
    let drained_again = run_cli(&paths, &app_url, &["purge-encrypted-file-fixture-objects"]);
    assert!(String::from_utf8_lossy(&drained_again.stdout).contains(
        "purge-encrypted-file-fixture-objects: selected=0 deleted=0 missing=0 acknowledged=0 skipped_current=0 failed=0"
    ));
    assert_final_purge_state(&owner, &fixture).await;
}
