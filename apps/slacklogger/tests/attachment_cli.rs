//! `slacklogger-attachments` against the dedicated synthetic database, run as
//! the importer role that `scripts/ops/owner-grants/attachments_grants.sql`
//! grants. Needs `psql` in PATH.

#![cfg(unix)]

use archive_adapters::PgStore;
use archive_objects::{ObjectLimits, ObjectRoot, RecipientPair, SealedObject, X25519Identity};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, postgres::PgPoolOptions};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output},
};
use uuid::Uuid;

#[path = "../../../tests/support/db_guard.rs"]
mod db_guard;

const KEY_VERSION: &str = "k22-attach-test-v1";
const IMPORTER: &str = "slacklogger_attachment_importer";

struct Directory(PathBuf);

impl Directory {
    fn new() -> Self {
        let path = std::env::temp_dir()
            .canonicalize()
            .expect("temporary directory")
            .join(format!("slacklogger-attachment-cli-{}", Uuid::new_v4()));
        private_directory(&path);
        Self(path)
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn private_directory(path: &Path) {
    fs::create_dir_all(path).expect("create directory");
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).expect("directory mode");
}

fn private_file(path: &Path, content: impl AsRef<[u8]>) {
    fs::write(path, content).expect("write file");
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).expect("file mode");
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// A prepared import source, built the way the off-machine script builds it:
/// every object encrypted to the service and recovery recipients.
struct Source {
    root: PathBuf,
    staging: ObjectRoot,
    recipients: RecipientPair,
    staging_workspace: Uuid,
    lines: Vec<String>,
    current: usize,
    objects: usize,
    unavailable: usize,
}

struct Prepared {
    object_ref: Uuid,
    sealed: SealedObject,
    plaintext: Vec<u8>,
}

impl Source {
    fn new(directory: &Path, name: &str, recipients: RecipientPair) -> Self {
        let root = directory.join(name);
        private_directory(&root);
        let staging = directory.join(format!("{name}-staging"));
        private_directory(&staging);
        Self {
            root,
            staging: ObjectRoot::open(staging, ObjectLimits::default()).expect("staging root"),
            recipients,
            staging_workspace: Uuid::new_v4(),
            lines: Vec::new(),
            current: 0,
            objects: 0,
            unavailable: 0,
        }
    }

    fn object(&mut self, slack_file_id: Option<&str>, origin: &str, plaintext: &[u8]) -> Prepared {
        let object_ref = Uuid::new_v4();
        let sealed = self
            .staging
            .seal(
                self.staging_workspace,
                object_ref,
                &self.recipients,
                &mut &plaintext[..],
            )
            .expect("seal synthetic object");
        let name = object_ref.to_string();
        let shard = self.root.join("objects").join(&name[..2]);
        private_directory(&shard);
        fs::copy(
            self.staging.object_path(self.staging_workspace, object_ref),
            shard.join(format!("{name}.age")),
        )
        .expect("copy ciphertext");
        self.lines.push(
            serde_json::json!({
                "type": "object", "object_ref": name, "slack_file_id": slack_file_id,
                "origin": origin, "content_bytes": sealed.content_bytes,
                "content_sha256": hex(&sealed.content_sha256),
                "object_bytes": sealed.object_bytes,
                "object_sha256": hex(&sealed.object_sha256),
            })
            .to_string(),
        );
        self.objects += 1;
        if origin == "fetched" {
            self.current += 1;
        }
        Prepared {
            object_ref,
            sealed,
            plaintext: plaintext.to_vec(),
        }
    }

    fn unavailable(&mut self, slack_file_id: &str, reason: &str) {
        self.lines.push(
            serde_json::json!({
                "type": "unavailable", "slack_file_id": slack_file_id, "reason": reason,
            })
            .to_string(),
        );
        self.unavailable += 1;
    }

    fn write_list(&self) {
        let header = serde_json::json!({
            "schema": "slacklogger-attachment-import/1", "key_version": KEY_VERSION,
            "ok_file_ids": self.current, "objects": self.objects,
            "unavailable": self.unavailable,
        });
        let text: String = std::iter::once(header.to_string())
            .chain(self.lines.iter().cloned())
            .map(|line| format!("{line}\n"))
            .collect();
        private_file(&self.root.join("import.jsonl"), text);
    }
}

/// One synthetic channel with messages and attachment rows.
struct Seed {
    workspace_id: Uuid,
    channel_id: Uuid,
    team_id: String,
    slack_channel_id: String,
    messages: i64,
}

impl Seed {
    async fn new(owner: &PgPool) -> Self {
        let suffix = Uuid::new_v4().simple().to_string().to_uppercase();
        let seed = Self {
            workspace_id: Uuid::new_v4(),
            channel_id: Uuid::new_v4(),
            team_id: format!("T{suffix}"),
            slack_channel_id: format!("C{suffix}"),
            messages: 0,
        };
        sqlx::query(
            "INSERT INTO workspaces (id, slack_team_id, display_name, state)
             VALUES ($1, $2, 'Synthetic importer', 'enabled')",
        )
        .bind(seed.workspace_id)
        .bind(&seed.team_id)
        .execute(owner)
        .await
        .expect("workspace");
        sqlx::query(
            "INSERT INTO channels (id, workspace_id, slack_channel_id, name, kind, collected)
             VALUES ($1, $2, $3, 'synthetic-importer', 'public', true)",
        )
        .bind(seed.channel_id)
        .bind(seed.workspace_id)
        .bind(&seed.slack_channel_id)
        .execute(owner)
        .await
        .expect("channel");
        seed
    }

    async fn message(&mut self, owner: &PgPool, state: &str) -> Uuid {
        self.messages += 1;
        let id = Uuid::new_v4();
        let micros = 1_702_000_000_000_000_i64 + self.messages * 1_000_000;
        sqlx::query(
            "INSERT INTO messages
                (id, workspace_id, channel_id, source_team_id, source_channel_id, source_ts,
                 source_ts_micros, author_slack_user_id, body_text, state, content_version,
                 source_version_micros, content_hash, created_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, 'USYNTHETIC', 'synthetic', $8, 'v1', $7,
                     $9, now())",
        )
        .bind(id)
        .bind(self.workspace_id)
        .bind(self.channel_id)
        .bind(&self.team_id)
        .bind(&self.slack_channel_id)
        .bind(format!("{}.{:06}", micros / 1_000_000, micros % 1_000_000))
        .bind(micros)
        .bind(state)
        .bind(Sha256::digest(b"synthetic").to_vec())
        .execute(owner)
        .await
        .expect("message");
        id
    }

    /// A pending file row linked to a new message in the given state.
    async fn file(&mut self, owner: &PgPool, slack_file_id: &str, size: i64, state: &str) -> Uuid {
        let message_id = self.message(owner, state).await;
        let file_id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO files (id, workspace_id, slack_file_id, name, size_bytes, state)
             VALUES ($1, $2, $3, 'synthetic.bin', $4, 'pending')",
        )
        .bind(file_id)
        .bind(self.workspace_id)
        .bind(slack_file_id)
        .bind(size)
        .execute(owner)
        .await
        .expect("file");
        sqlx::query("INSERT INTO message_files (message_id, file_id) VALUES ($1, $2)")
            .bind(message_id)
            .bind(file_id)
            .execute(owner)
            .await
            .expect("link");
        file_id
    }
}

async fn file_state(owner: &PgPool, file_id: Uuid) -> (String, Option<String>, Option<String>) {
    sqlx::query_as("SELECT state, object_ref, unavailable_reason FROM files WHERE id = $1")
        .bind(file_id)
        .fetch_one(owner)
        .await
        .expect("file state")
}

async fn hold(owner: &PgPool, workspace_id: Uuid, object_ref: Uuid) -> Option<Option<String>> {
    sqlx::query_scalar(
        "SELECT hold_reason FROM file_objects WHERE workspace_id = $1 AND object_ref = $2",
    )
    .bind(workspace_id)
    .bind(object_ref.to_string())
    .fetch_optional(owner)
    .await
    .expect("ledger row")
}

fn apply_owner_sql(owner_url: &str, script: &str) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../scripts/ops/owner-grants")
        .join(script);
    let status = Command::new("psql")
        .arg(owner_url)
        .args(["-X", "-q", "-v", "ON_ERROR_STOP=1", "-v", "apply=1", "-f"])
        .arg(path)
        .output()
        .expect("psql must be in PATH");
    assert!(
        status.status.success(),
        "{script}: {}",
        String::from_utf8_lossy(&status.stderr)
    );
}

fn run(config: &Path, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_slacklogger-attachments"))
        .env_clear()
        .arg("--config")
        .arg(config)
        .args(arguments)
        .output()
        .expect("run slacklogger-attachments")
}

#[track_caller]
fn stdout(output: &Output, exit: i32) -> String {
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    assert_eq!(
        output.status.code(),
        Some(exit),
        "stdout: {text}\nstderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    text
}

/// The migrated dedicated database with the roles and owner grants.
async fn prepared_database() -> (String, PgPool) {
    let owner_url = std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL");
    let app_url = std::env::var("TEST_APP_DATABASE_URL").expect("TEST_APP_DATABASE_URL");
    db_guard::assert_dedicated_test_databases(&owner_url, &app_url);
    let owner = PgPoolOptions::new()
        .max_connections(4)
        .connect(&owner_url)
        .await
        .expect("owner connection");
    PgStore::migrate(&owner).await.expect("migrate");
    for role in [IMPORTER, "slacklogger_trial_web"] {
        sqlx::query(&format!(
            "DO $$ BEGIN
                 IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = '{role}') THEN
                     CREATE ROLE {role} LOGIN PASSWORD 'synthetic';
                 END IF;
             END $$"
        ))
        .execute(&owner)
        .await
        .expect("synthetic role");
    }
    // The timeline columns the production Web can already read.
    sqlx::query(
        "GRANT SELECT (id, workspace_id, name, mime_type, size_bytes, state)
         ON files TO slacklogger_trial_web",
    )
    .execute(&owner)
    .await
    .expect("existing web read grant");
    apply_owner_sql(&owner_url, "attachments_grants.sql");
    (owner_url, owner)
}

/// An owner-only importer configuration for one workspace, reading the service
/// identity from a file, with its own object root. Returns the configuration,
/// the object root and the importer's database URL.
fn importer_config(
    directory: &Directory,
    owner_url: &str,
    service: &X25519Identity,
    workspace_id: Uuid,
) -> (PathBuf, PathBuf, String) {
    use age::secrecy::ExposeSecret;
    let object_root = directory.0.join("object-root");
    private_directory(&object_root);
    let identity_file = directory.0.join("identity");
    private_file(
        &identity_file,
        format!("{}\n", service.to_string().expose_secret()),
    );
    let database_file = directory.0.join("database-url");
    let (_, endpoint) = owner_url.split_once('@').expect("owner URL");
    let importer_url = format!("postgres://{IMPORTER}:synthetic@{endpoint}");
    private_file(&database_file, format!("{importer_url}\n"));
    let config = directory.0.join("config.json");
    private_file(
        &config,
        serde_json::json!({
            "version": 1, "database_url_file": database_file,
            "workspace_id": workspace_id, "object_root": object_root,
            "key_version": KEY_VERSION, "key": {"identity_file": identity_file},
        })
        .to_string(),
    );
    (config, object_root, importer_url)
}

#[tokio::test]
#[ignore = "requires the dedicated synthetic PostgreSQL and psql"]
async fn the_importer_role_installs_publishes_holds_and_verifies() {
    let (owner_url, owner) = prepared_database().await;

    let directory = Directory::new();
    let service = X25519Identity::generate();
    let recovery = X25519Identity::generate();
    let recipients = RecipientPair::new(service.to_public(), recovery.to_public()).expect("pair");

    let mut seed = Seed::new(&owner).await;
    let tag = Uuid::new_v4().simple().to_string();
    let id = |name: &str| format!("F{name}_{tag}");
    let published = b"synthetic current attachment".to_vec();
    let published_file = seed
        .file(&owner, &id("READY"), published.len() as i64, "visible")
        .await;
    let resized_file = seed.file(&owner, &id("SIZE"), 999, "visible").await;
    let hidden_file = seed.file(&owner, &id("HIDDEN"), 6, "deleted").await;
    let missing_file = seed.file(&owner, &id("MISSING"), 7, "visible").await;
    let unresolved_message = seed.message(&owner, "visible").await;
    sqlx::query(
        "INSERT INTO message_unresolved_files
            (id, message_id, slack_file_id, reason, source_file_sha256, record_index,
             attachment_index, parser_revision)
         VALUES ($1, $2, $3, 'metadata_missing', $4, 0, 0, 'synthetic')",
    )
    .bind(Uuid::new_v4())
    .bind(unresolved_message)
    .bind(id("UNRESOLVED"))
    .bind("0".repeat(64))
    .execute(&owner)
    .await
    .expect("unresolved reference");

    let mut source = Source::new(&directory.0, "source", recipients.clone());
    let ready = source.object(Some(&id("READY")), "fetched", &published);
    let older = source.object(Some(&id("READY")), "superseded", b"synthetic older content");
    let resized = source.object(Some(&id("SIZE")), "fetched", b"synthetic resized");
    let hidden = source.object(Some(&id("HIDDEN")), "fetched", b"hidden");
    let unknown = source.object(Some(&id("UNKNOWN")), "fetched", b"synthetic unknown");
    let unresolved = source.object(Some(&id("UNRESOLVED")), "fetched", b"synthetic unresolved");
    let quarantined = source.object(
        Some(&id("MISSING")),
        "quarantine",
        b"<html>synthetic</html>",
    );
    let manifest = source.object(None, "manifest", b"{\"synthetic\":true}\n");
    source.unavailable(&id("MISSING"), "html_page");
    source.unavailable(&id("NOROW"), "not_found");
    source.write_list();

    let (config, object_root, importer_url) =
        importer_config(&directory, &owner_url, &service, seed.workspace_id);
    let source_argument = source.root.to_str().expect("path").to_owned();

    // One selected file first, as in the first production step.
    let only = directory.0.join("only");
    private_file(&only, format!("{}\n", id("READY")));
    let only_argument = only.to_str().expect("path").to_owned();
    let report = stdout(
        &run(
            &config,
            &[
                "import",
                "--source",
                &source_argument,
                "--only",
                &only_argument,
            ],
        ),
        0,
    );
    assert!(report.contains("objects=2 installed=2 "), "{report}");
    assert!(report.contains("current_files=1 ready=1 "), "{report}");
    assert!(report.contains("other_objects_held=1\n"), "{report}");
    assert!(report.ends_with("result=pass\n"), "{report}");
    assert_eq!(
        file_state(&owner, published_file).await,
        ("ready".to_owned(), Some(ready.object_ref.to_string()), None)
    );
    private_file(&only, format!("{}\nFNOT_IN_LIST\n", id("READY")));
    let report = stdout(
        &run(
            &config,
            &[
                "import",
                "--source",
                &source_argument,
                "--only",
                &only_argument,
            ],
        ),
        3,
    );
    assert!(report.contains("not_listed=1 result=fail"), "{report}");

    // Everything, then everything again: the same outcome and nothing new.
    let first = stdout(&run(&config, &["import", "--source", &source_argument]), 0);
    assert!(
        first.contains(
            "objects=8 installed=6 already_installed=2 registered=6 already_registered=2 failed=0\n"
        ),
        "{first}"
    );
    assert!(
        first.contains(
            "current_files=5 ready=1 held_no_file_row=1 held_unresolved=1 held_not_ready=2 detached=0 republished=0\n"
        ),
        "{first}"
    );
    assert!(
        first.contains(
            "unavailable_marked=1 unavailable_already_stored=0 unavailable_no_file_row=1\n"
        ),
        "{first}"
    );
    assert!(first.ends_with("result=pass\n"), "{first}");
    let second = stdout(&run(&config, &["import", "--source", &source_argument]), 0);
    assert!(
        second.contains(
            "objects=8 installed=0 already_installed=8 registered=0 already_registered=8 failed=0\n"
        ),
        "{second}"
    );
    assert!(second.contains("current_files=5 ready=1 "), "{second}");
    assert!(second.ends_with("result=pass\n"), "{second}");
    assert!(!second.contains(&tag), "reports carry counts only");

    for (prepared, expected) in [
        (&ready, None),
        (&older, Some("superseded")),
        (&resized, Some("not_ready")),
        (&hidden, Some("not_ready")),
        (&unknown, Some("no_file_row")),
        (&unresolved, Some("unresolved")),
        (&quarantined, Some("quarantined")),
        (&manifest, Some("manifest")),
    ] {
        assert_eq!(
            hold(&owner, seed.workspace_id, prepared.object_ref).await,
            Some(expected.map(str::to_owned))
        );
    }
    for file_id in [resized_file, hidden_file] {
        assert_eq!(
            file_state(&owner, file_id).await,
            ("pending".to_owned(), None, None)
        );
    }
    assert_eq!(
        file_state(&owner, missing_file).await,
        ("failed".to_owned(), None, Some("html_page".to_owned()))
    );

    // Read back, copy list, skip list and extraction.
    let verified = stdout(&run(&config, &["verify"]), 0);
    assert_eq!(
        verified,
        "verify: rows=8 ok=8 missing=0 mismatch=0 files_without_row=0 other_entries=0 result=pass\n"
    );
    let listing = stdout(&run(&config, &["list"]), 0);
    let rows: Vec<serde_json::Value> = listing
        .lines()
        .map(|line| serde_json::from_str(line).expect("list line"))
        .collect();
    assert_eq!(rows[0]["objects"], 8);
    assert_eq!(rows.len(), 9);
    for row in &rows[1..] {
        let path = object_root.join(row["path"].as_str().expect("path"));
        let bytes = fs::read(path).expect("listed object");
        assert_eq!(row["object_sha256"], hex(&Sha256::digest(&bytes)));
    }
    // Each row names its origin and file, so a quarantined body stays tied to it.
    assert!(rows[1..].iter().any(|row| row["origin"] == "quarantine"
        && row["slack_file_id"] == id("MISSING").as_str()
        && row["content_sha256"] == hex(&quarantined.sealed.content_sha256)));
    assert!(
        rows[1..]
            .iter()
            .any(|row| row["origin"] == "manifest" && row["slack_file_id"].is_null())
    );
    let mut skip: Vec<String> = stdout(&run(&config, &["skip-ids"]), 0)
        .lines()
        .map(str::to_owned)
        .collect();
    skip.sort();
    let mut expected: Vec<String> = ["HIDDEN", "READY", "SIZE", "UNKNOWN", "UNRESOLVED"]
        .into_iter()
        .map(id)
        .collect();
    expected.sort();
    assert_eq!(skip, expected);
    // A held object can still be taken out.
    let output = run(
        &config,
        &["extract", "--object-ref", &unknown.object_ref.to_string()],
    );
    stdout(&output, 0);
    assert_eq!(output.stdout, unknown.plaintext);
    assert_eq!(unknown.sealed.content_bytes, output.stdout.len() as u64);
    assert_eq!(
        stdout(&run(&config, &["token-status"]), 0),
        "token-status: not_applicable\n"
    );

    // Damage is found, and nothing is repaired or removed.
    let name = older.object_ref.to_string();
    let stored = object_root
        .join(seed.workspace_id.to_string())
        .join(&name[..2])
        .join(format!("{name}.age"));
    let original = fs::read(&stored).expect("stored object");
    let mut damaged = original.clone();
    *damaged.last_mut().expect("bytes") ^= 1;
    fs::write(&stored, &damaged).expect("damage");
    let stray = stored.with_file_name(format!("{}.age", Uuid::new_v4()));
    fs::write(&stray, b"stray").expect("stray");
    let verified = stdout(&run(&config, &["verify"]), 3);
    assert_eq!(
        verified,
        "verify: rows=8 ok=7 missing=0 mismatch=1 files_without_row=1 other_entries=0 result=fail\n"
    );
    let output = run(&config, &["extract", "--object-ref", &name]);
    assert_eq!(output.status.code(), Some(3));
    assert!(output.stdout.is_empty());
    // The importer never overwrites the damaged object.
    let report = stdout(&run(&config, &["import", "--source", &source_argument]), 3);
    assert!(report.contains("failed=1\n"), "{report}");
    assert_eq!(fs::read(&stored).expect("unchanged"), damaged);
    fs::write(&stored, &original).expect("restore");
    fs::remove_file(&stray).expect("remove stray");

    // An object encrypted for one recipient only, or altered in transit,
    // never reaches the ledger.
    let mut bad = Source::new(&directory.0, "bad", recipients.clone());
    let altered = bad.object(Some(&id("ALTERED")), "fetched", b"synthetic altered");
    let single = bad.object(Some(&id("SINGLE")), "fetched", b"synthetic single");
    let altered_path = |object_ref: Uuid| {
        let name = object_ref.to_string();
        bad.root
            .join("objects")
            .join(&name[..2])
            .join(format!("{name}.age"))
    };
    let mut bytes = fs::read(altered_path(altered.object_ref)).expect("altered");
    *bytes.last_mut().expect("bytes") ^= 1;
    fs::write(altered_path(altered.object_ref), bytes).expect("alter");
    let one_recipient =
        age::encrypt(&service.to_public(), &single.plaintext).expect("single recipient");
    fs::write(altered_path(single.object_ref), &one_recipient).expect("replace");
    bad.lines[1] = serde_json::json!({
        "type": "object", "object_ref": single.object_ref.to_string(),
        "slack_file_id": id("SINGLE"), "origin": "fetched",
        "content_bytes": single.sealed.content_bytes,
        "content_sha256": hex(&single.sealed.content_sha256),
        "object_bytes": one_recipient.len(),
        "object_sha256": hex(&Sha256::digest(&one_recipient)),
    })
    .to_string();
    bad.write_list();
    let bad_argument = bad.root.to_str().expect("path").to_owned();
    let report = stdout(&run(&config, &["import", "--source", &bad_argument]), 3);
    assert!(report.contains("failed=2\n"), "{report}");
    for object_ref in [altered.object_ref, single.object_ref] {
        assert_eq!(hold(&owner, seed.workspace_id, object_ref).await, None);
    }

    // The delivery log keeps one year. Only older rows can be removed, and no
    // row can be changed, by any role.
    let principal = Uuid::new_v4();
    for age in ["13 months", "11 months", "1 minute"] {
        sqlx::query(
            "INSERT INTO file_access_log (occurred_at, workspace_id, principal_id, outcome)
             VALUES (now() - $1::interval, $2, $3, 'denied')",
        )
        .bind(age)
        .bind(seed.workspace_id)
        .bind(principal)
        .execute(&owner)
        .await
        .expect("synthetic log row");
    }
    // The importer role cannot delete anything else or write the delivery log.
    let importer = PgPoolOptions::new()
        .max_connections(1)
        .connect(&importer_url)
        .await
        .expect("importer connection");
    for statement in [
        "DELETE FROM files",
        "DELETE FROM jobs",
        "DELETE FROM file_objects",
        "DELETE FROM file_access_log",
        "DELETE FROM file_access_log WHERE occurred_at > now() - interval '2 months'",
        "UPDATE file_access_log SET occurred_at = now() - interval '2 years'",
        "SELECT principal_id FROM file_access_log",
        "UPDATE messages SET body_text = 'x'",
        "UPDATE files SET name = 'x'",
        "INSERT INTO file_access_log (workspace_id, principal_id, outcome)
         VALUES (gen_random_uuid(), gen_random_uuid(), 'denied')",
    ] {
        assert!(
            sqlx::query(statement).execute(&importer).await.is_err(),
            "{statement}"
        );
    }
    for statement in [
        "DELETE FROM file_access_log WHERE occurred_at > now() - interval '12 months'",
        "UPDATE file_access_log SET outcome = 'denied'",
        "TRUNCATE file_access_log",
    ] {
        assert!(
            sqlx::query(statement).execute(&owner).await.is_err(),
            "owner: {statement}"
        );
    }
    let remaining = || async {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM file_access_log WHERE principal_id = $1")
            .bind(principal)
            .fetch_one(&owner)
            .await
            .expect("log count")
    };
    assert_eq!(remaining().await, 3);
    assert_eq!(
        stdout(&run(&config, &["prune-access-log"]), 0),
        "prune-access-log: deleted=1 result=pass\n"
    );
    assert_eq!(remaining().await, 2);
    assert_eq!(
        stdout(&run(&config, &["prune-access-log"]), 0),
        "prune-access-log: deleted=0 result=pass\n"
    );
    // The delivery log grant for the Web can be applied and taken back.
    apply_owner_sql(&owner_url, "attachments_web_log_grant.sql");
    apply_owner_sql(&owner_url, "attachments_web_log_revoke.sql");

    // A file listed as unavailable can be fetched by a later run: it becomes
    // ready, and the quarantined body stays held.
    let mut later = Source::new(&directory.0, "later", recipients);
    let fetched = later.object(Some(&id("MISSING")), "fetched", b"fetched");
    later.write_list();
    let later_argument = later.root.to_str().expect("path");
    let report = stdout(&run(&config, &["import", "--source", later_argument]), 0);
    assert!(report.contains("current_files=1 ready=1 "), "{report}");
    assert_eq!(
        file_state(&owner, missing_file).await,
        (
            "ready".to_owned(),
            Some(fetched.object_ref.to_string()),
            None
        )
    );
    assert_eq!(
        hold(&owner, seed.workspace_id, fetched.object_ref).await,
        Some(None)
    );
    assert_eq!(
        hold(&owner, seed.workspace_id, quarantined.object_ref).await,
        Some(Some("quarantined".to_owned()))
    );
}

/// A 2750 root is the layout once the services run as separate users: the Web
/// reads through the root's group. Every stored object is 0640, and one the
/// group cannot read is not counted as stored.
#[tokio::test]
#[ignore = "requires the dedicated synthetic PostgreSQL and psql"]
async fn the_importer_keeps_a_shared_root_readable_by_its_group() {
    let (owner_url, owner) = prepared_database().await;
    let directory = Directory::new();
    let service = X25519Identity::generate();
    let recovery = X25519Identity::generate();
    let recipients = RecipientPair::new(service.to_public(), recovery.to_public()).expect("pair");
    let mut seed = Seed::new(&owner).await;
    let (config, object_root, _) =
        importer_config(&directory, &owner_url, &service, seed.workspace_id);
    let mode = |path: &Path| fs::metadata(path).expect("metadata").permissions().mode() & 0o7777;
    let set_mode = |path: &Path, mode: u32| {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("mode")
    };
    set_mode(&object_root, 0o2750);
    let slack_file_id = format!("FSHARED_{}", Uuid::new_v4().simple());
    let content = b"synthetic shared attachment".to_vec();
    let file_id = seed
        .file(&owner, &slack_file_id, content.len() as i64, "visible")
        .await;
    let mut source = Source::new(&directory.0, "source", recipients);
    let object = source.object(Some(&slack_file_id), "fetched", &content);
    source.write_list();
    let source_argument = source.root.to_str().expect("path").to_owned();
    let import = |exit: i32| {
        stdout(
            &run(&config, &["import", "--source", &source_argument]),
            exit,
        )
    };

    assert!(import(0).ends_with("result=pass\n"));
    assert_eq!(file_state(&owner, file_id).await.0, "ready");
    let object_ref = object.object_ref.to_string();
    let shard = object_root
        .join(seed.workspace_id.to_string())
        .join(&object_ref[..2]);
    let stored = shard.join(format!("{object_ref}.age"));
    assert_eq!(mode(&stored), 0o640);
    assert_eq!(mode(&shard), 0o2750);

    set_mode(&stored, 0o600);
    let report = import(3);
    assert!(report.contains("failed=1"), "{report}");
    assert!(report.ends_with("result=fail\n"), "{report}");
    set_mode(&stored, 0o640);
    assert!(import(0).ends_with("result=pass\n"));

    // Group readable without setgid is not a layout the importer writes into.
    set_mode(&object_root, 0o750);
    let output = run(&config, &["import", "--source", &source_argument]);
    stdout(&output, 1);
    assert!(String::from_utf8_lossy(&output.stderr).contains("attachments_object_root_invalid"));
    set_mode(&object_root, 0o700);
}

/// What the running collector does when a newer version of a published file has
/// another name or size: it retires the object reference and returns the row to
/// pending.
async fn reset_like_the_running_collector(owner: &PgPool, file_id: Uuid, name: &str, size: i64) {
    for statement in [
        "INSERT INTO file_object_uuid_allocations (workspace_id, object_ref, owner_file_id)
         SELECT workspace_id, object_ref, id FROM files WHERE id = $1
         ON CONFLICT (workspace_id, object_ref) DO NOTHING",
        "INSERT INTO file_object_uuid_registry (workspace_id, object_ref)
         SELECT workspace_id, object_ref FROM files WHERE id = $1
         ON CONFLICT (workspace_id, object_ref) DO NOTHING",
        "INSERT INTO file_object_retirements (id, file_id, object_ref)
         SELECT gen_random_uuid(), id, object_ref FROM files WHERE id = $1",
    ] {
        sqlx::query(statement)
            .bind(file_id)
            .execute(owner)
            .await
            .expect("retire the published object");
    }
    sqlx::query(
        "UPDATE files SET name = $2, size_bytes = $3, object_ref = NULL, checksum = NULL,
                crypto_format = NULL, key_version = NULL, state = 'pending',
                updated_at = clock_timestamp()
         WHERE id = $1",
    )
    .bind(file_id)
    .bind(name)
    .bind(size)
    .execute(owner)
    .await
    .expect("reset the file row");
}

async fn ledger_rows(owner: &PgPool, workspace_id: Uuid) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM file_objects WHERE workspace_id = $1")
        .bind(workspace_id)
        .fetch_one(owner)
        .await
        .expect("ledger count")
}

#[tokio::test]
#[ignore = "requires the dedicated synthetic PostgreSQL and psql"]
async fn a_row_reset_by_the_collector_is_published_again() {
    let (owner_url, owner) = prepared_database().await;
    let directory = Directory::new();
    let service = X25519Identity::generate();
    let recovery = X25519Identity::generate();
    let recipients = RecipientPair::new(service.to_public(), recovery.to_public()).expect("pair");
    let mut seed = Seed::new(&owner).await;
    let (config, object_root, _) =
        importer_config(&directory, &owner_url, &service, seed.workspace_id);
    let tag = Uuid::new_v4().simple().to_string();
    let (renamed_id, resized_id) = (format!("FRENAMED_{tag}"), format!("FRESIZED_{tag}"));
    let content = b"synthetic renamed attachment".to_vec();
    let renamed = seed
        .file(&owner, &renamed_id, content.len() as i64, "visible")
        .await;
    let resized = seed.file(&owner, &resized_id, 7, "visible").await;
    let mut source = Source::new(&directory.0, "source", recipients.clone());
    let original = source.object(Some(&renamed_id), "fetched", &content);
    source.object(Some(&resized_id), "fetched", b"resized");
    source.write_list();
    let source_argument = source.root.to_str().expect("path").to_owned();
    // Every one of these runs passes, so the sender can clear what it sent.
    let import = |expected: &str| {
        let report = stdout(&run(&config, &["import", "--source", &source_argument]), 0);
        assert!(report.contains(expected), "{report}");
        assert!(report.ends_with("result=pass\n"), "{report}");
    };
    import(
        "current_files=2 ready=2 held_no_file_row=0 held_unresolved=0 held_not_ready=0 detached=0 republished=0\n",
    );
    let stored_path = |object_ref: &str| {
        object_root
            .join(seed.workspace_id.to_string())
            .join(&object_ref[..2])
            .join(format!("{object_ref}.age"))
    };
    let original_ref = original.object_ref.to_string();
    let stored = fs::read(stored_path(&original_ref)).expect("published ciphertext");
    let refetch_ids = || stdout(&run(&config, &["refetch-ids"]), 0);
    assert_eq!(refetch_ids(), "");

    reset_like_the_running_collector(&owner, renamed, "renamed.bin", content.len() as i64).await;
    reset_like_the_running_collector(&owner, resized, "synthetic.bin", 8).await;
    // Only the changed size needs a new fetch; the renamed one is stored.
    assert_eq!(refetch_ids(), format!("{resized_id}\n"));
    // While no visible message shows the file, the new copy stays held.
    let visibility = |state: &'static str| {
        sqlx::query(
            "UPDATE messages SET state = $2 WHERE id IN
                 (SELECT message_id FROM message_files WHERE file_id = $1)",
        )
        .bind(renamed)
        .bind(state)
        .execute(&owner)
    };
    visibility("deleted").await.expect("hide");
    import(
        "current_files=2 ready=0 held_no_file_row=0 held_unresolved=0 held_not_ready=1 detached=1 republished=0\n",
    );
    assert_eq!(ledger_rows(&owner, seed.workspace_id).await, 3);
    visibility("visible").await.expect("show");
    // The held copy is published; no further copy is made.
    import(
        "current_files=2 ready=1 held_no_file_row=0 held_unresolved=0 held_not_ready=0 detached=1 republished=1\n",
    );
    assert_eq!(ledger_rows(&owner, seed.workspace_id).await, 3);
    let (state, object_ref, _) = file_state(&owner, renamed).await;
    let copy_ref = object_ref.expect("published again");
    assert_eq!(state, "ready");
    assert_ne!(copy_ref, original_ref);
    let name: String = sqlx::query_scalar("SELECT name FROM files WHERE id = $1")
        .bind(renamed)
        .fetch_one(&owner)
        .await
        .expect("name");
    assert_eq!(name, "renamed.bin", "the collector's name stays");
    // The original is neither removed nor changed, and both stay released.
    assert_eq!(fs::read(stored_path(&original_ref)).expect("kept"), stored);
    assert_eq!(fs::read(stored_path(&copy_ref)).expect("copy"), stored);
    for object_ref in [&original_ref, &copy_ref] {
        let object_ref = object_ref.parse().expect("object id");
        assert_eq!(
            hold(&owner, seed.workspace_id, object_ref).await,
            Some(None)
        );
    }
    let output = run(&config, &["extract", "--object-ref", &copy_ref]);
    stdout(&output, 0);
    assert_eq!(output.stdout, content);
    // Later runs follow the copy, and another reset makes one more.
    import(
        "ready=1 held_no_file_row=0 held_unresolved=0 held_not_ready=0 detached=1 republished=0\n",
    );
    assert_eq!(ledger_rows(&owner, seed.workspace_id).await, 3);
    reset_like_the_running_collector(&owner, renamed, "renamed-again.bin", content.len() as i64)
        .await;
    import(
        "ready=1 held_no_file_row=0 held_unresolved=0 held_not_ready=0 detached=1 republished=1\n",
    );
    assert_eq!(ledger_rows(&owner, seed.workspace_id).await, 4);
    // A changed size is never published with the old content.
    assert_eq!(
        file_state(&owner, resized).await,
        ("pending".to_owned(), None, None)
    );
    assert_eq!(
        stdout(&run(&config, &["verify"]), 0),
        "verify: rows=4 ok=4 missing=0 mismatch=0 files_without_row=0 other_entries=0 result=pass\n"
    );

    // Fetched again with the new size, it is published like any new version.
    assert_eq!(refetch_ids(), format!("{resized_id}\n"));
    let mut refetched = Source::new(&directory.0, "refetched", recipients);
    let newer = refetched.object(Some(&resized_id), "fetched", b"resized!");
    refetched.write_list();
    let argument = refetched.root.to_str().expect("path");
    let report = stdout(&run(&config, &["import", "--source", argument]), 0);
    assert!(report.contains("current_files=1 ready=1 "), "{report}");
    assert!(report.contains(" detached=0 republished=0\n"), "{report}");
    assert_eq!(
        file_state(&owner, resized).await,
        ("ready".to_owned(), Some(newer.object_ref.to_string()), None)
    );
    assert_eq!(refetch_ids(), "");
}

#[tokio::test]
#[ignore = "requires the dedicated synthetic PostgreSQL and psql"]
async fn a_ready_row_of_a_new_size_takes_the_new_content_and_keeps_the_old() {
    let (owner_url, owner) = prepared_database().await;
    let directory = Directory::new();
    let service = X25519Identity::generate();
    let recovery = X25519Identity::generate();
    let recipients = RecipientPair::new(service.to_public(), recovery.to_public()).expect("pair");
    let mut seed = Seed::new(&owner).await;
    let (config, object_root, _) =
        importer_config(&directory, &owner_url, &service, seed.workspace_id);
    let slack_id = format!("FSIZED_{}", Uuid::new_v4().simple());
    let first_content = b"synthetic first version".to_vec();
    let second_content = b"synthetic second, longer version".to_vec();
    let file = seed
        .file(&owner, &slack_id, first_content.len() as i64, "visible")
        .await;
    let mut first_list = Source::new(&directory.0, "first", recipients.clone());
    let first = first_list.object(Some(&slack_id), "fetched", &first_content);
    first_list.write_list();
    let mut second_list = Source::new(&directory.0, "second", recipients);
    let second = second_list.object(Some(&slack_id), "fetched", &second_content);
    second_list.write_list();
    let import = |source: &Path, expected: &str| {
        let argument = source.to_str().expect("path").to_owned();
        let report = stdout(&run(&config, &["import", "--source", &argument]), 0);
        assert!(report.contains(expected), "{report}");
        assert!(report.ends_with("result=pass\n"), "{report}");
    };
    // The size is written without resetting the row, as a writer that only
    // records what a later read declared does.
    let declare_size = |size: usize| {
        sqlx::query("UPDATE files SET size_bytes = $2 WHERE id = $1")
            .bind(file)
            .bind(size as i64)
            .execute(&owner)
    };
    let stored_path = |object_ref: &str| {
        object_root
            .join(seed.workspace_id.to_string())
            .join(&object_ref[..2])
            .join(format!("{object_ref}.age"))
    };
    let refetch_ids = || stdout(&run(&config, &["refetch-ids"]), 0);
    let first_ref = first.object_ref.to_string();
    let second_ref = second.object_ref.to_string();
    import(&first_list.root, "ready=1 ");
    let first_stored = fs::read(stored_path(&first_ref)).expect("first ciphertext");

    declare_size(second_content.len()).await.expect("new size");
    assert_eq!(refetch_ids(), format!("{slack_id}\n"));
    // The old content is not published for the new size, and the row is left
    // as it is until the new content arrives.
    import(
        &first_list.root,
        "ready=0 held_no_file_row=0 held_unresolved=0 held_not_ready=0 detached=1 republished=0\n",
    );
    let (state, object_ref, _) = file_state(&owner, file).await;
    assert_eq!(
        (state.as_str(), object_ref.as_deref()),
        ("ready", Some(first_ref.as_str()))
    );
    import(
        &second_list.root,
        "ready=1 held_no_file_row=0 held_unresolved=0 held_not_ready=0 detached=0 republished=0\n",
    );
    let (state, object_ref, _) = file_state(&owner, file).await;
    assert_eq!(
        (state.as_str(), object_ref.as_deref()),
        ("ready", Some(second_ref.as_str()))
    );
    assert_eq!(refetch_ids(), "");
    import(&second_list.root, "ready=1 ");
    assert_eq!(ledger_rows(&owner, seed.workspace_id).await, 2);

    // The first size comes back: the stored first content is published again.
    declare_size(first_content.len()).await.expect("first size");
    assert_eq!(refetch_ids(), "");
    import(
        &first_list.root,
        "ready=1 held_no_file_row=0 held_unresolved=0 held_not_ready=0 detached=0 republished=1\n",
    );
    let (state, object_ref, _) = file_state(&owner, file).await;
    assert_eq!(state, "ready");
    let current_ref = object_ref.expect("published again");
    let output = run(&config, &["extract", "--object-ref", &current_ref]);
    stdout(&output, 0);
    assert_eq!(output.stdout, first_content);
    // Every version stays released in the ledger with its bytes, and nothing
    // was queued for deletion.
    for object_ref in [&first_ref, &second_ref, &current_ref] {
        assert_eq!(
            hold(
                &owner,
                seed.workspace_id,
                object_ref.parse().expect("object id")
            )
            .await,
            Some(None)
        );
        assert!(stored_path(object_ref).is_file());
    }
    assert_eq!(
        fs::read(stored_path(&first_ref)).expect("kept"),
        first_stored
    );
    let retirements: i64 =
        sqlx::query_scalar("SELECT count(*) FROM file_object_retirements WHERE file_id = $1")
            .bind(file)
            .fetch_one(&owner)
            .await
            .expect("retirements");
    assert_eq!(retirements, 0);
    assert_eq!(
        stdout(&run(&config, &["verify"]), 0),
        "verify: rows=3 ok=3 missing=0 mismatch=0 files_without_row=0 other_entries=0 result=pass\n"
    );
}

async fn unresolved(owner: &PgPool, message_id: Uuid, slack_file_id: &str, reason: &str) {
    sqlx::query(
        "INSERT INTO message_unresolved_files
            (id, message_id, slack_file_id, reason, source_file_sha256, record_index,
             attachment_index, parser_revision)
         VALUES ($1, $2, $3, $4, $5, 0, 0, 'synthetic')",
    )
    .bind(Uuid::new_v4())
    .bind(message_id)
    .bind(slack_file_id)
    .bind(reason)
    .bind("0".repeat(64))
    .execute(owner)
    .await
    .expect("unresolved reference");
}

/// (files rows, message links, labelled references) of one workspace.
async fn link_counts(owner: &PgPool, workspace_id: Uuid) -> (i64, i64, i64) {
    sqlx::query_as(
        "SELECT (SELECT count(*) FROM files WHERE workspace_id = $1),
                (SELECT count(*) FROM message_files l JOIN files f ON f.id = l.file_id
                 WHERE f.workspace_id = $1),
                (SELECT count(*) FROM message_unresolved_files u
                 JOIN messages m ON m.id = u.message_id
                 WHERE m.workspace_id = $1 AND u.availability IS NOT NULL)",
    )
    .bind(workspace_id)
    .fetch_one(owner)
    .await
    .expect("link counts")
}

#[tokio::test]
#[ignore = "requires the dedicated synthetic PostgreSQL and psql"]
async fn linking_unresolved_references_checks_applies_publishes_and_reverts() {
    let (owner_url, owner) = prepared_database().await;
    // A run before may have left the grants of this step.
    apply_owner_sql(&owner_url, "attachments_link_revoke.sql");
    let directory = Directory::new();
    let service = X25519Identity::generate();
    let recipients =
        RecipientPair::new(service.to_public(), X25519Identity::generate().to_public())
            .expect("pair");

    let mut seed = Seed::new(&owner).await;
    let tag = Uuid::new_v4().simple().to_string();
    let id = |name: &str| format!("F{name}_{tag}");
    let content = b"synthetic saved attachment".to_vec();
    // One saved file shared by two shown messages and one removed message.
    for state in ["visible", "visible", "deleted"] {
        let message = seed.message(&owner, state).await;
        unresolved(&owner, message, &id("SAVED"), "metadata_missing").await;
    }
    for (name, reason) in [
        ("FREE", "metadata_missing"),
        ("QUARANTINE", "metadata_missing"),
        ("GONE", "tombstoned"),
    ] {
        let message = seed.message(&owner, "visible").await;
        unresolved(&owner, message, &id(name), reason).await;
    }

    let mut source = Source::new(&directory.0, "source", recipients);
    let saved = source.object(Some(&id("SAVED")), "fetched", &content);
    source.write_list();
    let (config, _, importer_url) =
        importer_config(&directory, &owner_url, &service, seed.workspace_id);
    let source_argument = source.root.to_str().expect("path").to_owned();
    let held = stdout(&run(&config, &["import", "--source", &source_argument]), 0);
    assert!(held.contains("held_unresolved=1 "), "{held}");

    let list = directory.0.join("link.jsonl");
    let write_list = |files: &[(&str, &str)]| {
        let mut lines = vec![serde_json::json!({
            "schema": "slacklogger-attachment-link/1",
            "files": files.len(), "labels": 3,
        })];
        for (name, file_name) in files {
            lines.push(serde_json::json!({
                "type": "file", "slack_file_id": id(name), "name": file_name,
                "mime_type": "", "size_bytes": content.len(),
            }));
        }
        for (name, availability) in [
            ("FREE", "free_plan_hidden"),
            ("QUARANTINE", "quarantined"),
            // Slack's own reason already explains a deleted file.
            ("GONE", "free_plan_hidden"),
        ] {
            lines.push(serde_json::json!({
                "type": "label", "slack_file_id": id(name), "availability": availability,
            }));
        }
        let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
        private_file(&list, text);
    };
    write_list(&[
        ("SAVED", "synthetic-saved.txt"),
        ("UNREFERENCED", "synthetic-other.txt"),
    ]);
    let list_argument = list.to_str().expect("path").to_owned();
    let check = ["link-unresolved", "--list", &list_argument];
    let apply = ["link-unresolved", "--list", &list_argument, "--apply"];

    // Without the temporary grants nothing is written.
    assert_eq!(run(&config, &apply).status.code(), Some(1));
    assert_eq!(link_counts(&owner, seed.workspace_id).await, (0, 0, 0));
    apply_owner_sql(&owner_url, "attachments_link_grants.sql");

    let expected = |mode: &str| {
        format!(
            "link-unresolved: mode={mode} files=2 created=1 existing=0 links=2 \
             no_reference=1 unchanged=0 purged=0 invalid=0 failed=0\n\
             link-unresolved: labels=3 free_plan_hidden_rows=1 quarantined_rows=1 \
             result=pass\n"
        )
    };
    assert_eq!(stdout(&run(&config, &check), 0), expected("check"));
    assert_eq!(link_counts(&owner, seed.workspace_id).await, (0, 0, 0));
    assert_eq!(stdout(&run(&config, &apply), 0), expected("apply"));
    assert_eq!(link_counts(&owner, seed.workspace_id).await, (1, 2, 2));
    let again = stdout(&run(&config, &apply), 0);
    assert!(
        again.contains("created=0 existing=0 links=0 no_reference=1 unchanged=1 "),
        "{again}"
    );
    assert!(
        again.contains("free_plan_hidden_rows=0 quarantined_rows=0 "),
        "{again}"
    );

    // The next import publishes the held object on the new row.
    let published = stdout(&run(&config, &["import", "--source", &source_argument]), 0);
    assert!(
        published.contains("current_files=1 ready=1 "),
        "{published}"
    );
    assert_eq!(
        hold(&owner, seed.workspace_id, saved.object_ref).await,
        Some(None)
    );
    let file_id: Uuid =
        sqlx::query_scalar("SELECT id FROM files WHERE workspace_id = $1 AND slack_file_id = $2")
            .bind(seed.workspace_id)
            .bind(id("SAVED"))
            .fetch_one(&owner)
            .await
            .expect("linked file");
    assert_eq!(
        file_state(&owner, file_id).await,
        ("ready".to_owned(), Some(saved.object_ref.to_string()), None)
    );

    // A name the collector would refuse is counted and fails the run.
    write_list(&[("SAVED", "synthetic/invalid")]);
    let invalid = stdout(&run(&config, &check), 3);
    assert!(invalid.contains(" invalid=1 "), "{invalid}");
    // A truncated list changes nothing.
    private_file(
        &list,
        "{\"schema\":\"slacklogger-attachment-link/1\",\"files\":1,\"labels\":0}\n",
    );
    assert_eq!(run(&config, &apply).status.code(), Some(2));

    apply_owner_sql(&owner_url, "attachments_link_revoke.sql");
    let importer = PgPoolOptions::new()
        .max_connections(1)
        .connect(&importer_url)
        .await
        .expect("importer connection");
    for statement in [
        "INSERT INTO message_files (message_id, file_id) SELECT message_id, file_id FROM message_files LIMIT 0",
        "UPDATE message_unresolved_files SET availability = NULL",
    ] {
        assert!(
            sqlx::query(statement).execute(&importer).await.is_err(),
            "{statement}"
        );
    }

    // The revert takes the links and labels back and keeps the file and object.
    apply_owner_sql(&owner_url, "attachments_link_revert.sql");
    assert_eq!(link_counts(&owner, seed.workspace_id).await, (1, 0, 0));
    assert_eq!(
        hold(&owner, seed.workspace_id, saved.object_ref).await,
        Some(None)
    );
}
