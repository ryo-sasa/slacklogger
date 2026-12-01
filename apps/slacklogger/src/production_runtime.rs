//! Production orchestration: pinned metadata, bounded originals, fixed scope.
use super::*;
use archive_adapters::{LedgerImportManifest, LedgerManifestPin, LedgerManifestUnitRun};
use archive_sources::OfflineImportOptions;
use serde::Deserialize;
use slacklogger::production_admission as contract;
use std::{
    collections::BTreeSet,
    ffi::CString,
    os::fd::{AsRawFd, FromRawFd},
};

const METADATA_LIMIT: usize = 2 * 1024 * 1024;
const SOURCE_LIMIT: usize = 16 * 1024 * 1024;
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PinDocument {
    source_manifest_sha256: String,
    source_team_id: String,
    workspace_id: Uuid,
    channel_id: Uuid,
    database_target_sha256: String,
    mapping_revision: String,
    mapping_evidence_sha256: String,
    approved_source_sha256: BTreeSet<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LocatorDocument {
    revision: String,
    entries: Vec<LocatorEntry>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LocatorEntry {
    unit_index: i64,
    source_sha256: String,
    path: PathBuf,
}

pub(super) fn active() -> bool {
    env::var("SLACKLOGGER_MODE").ok().as_deref() == Some(contract::MODE)
}
fn rejected() -> CliError {
    CliError::Config("k22 production admission rejected")
}
fn hash(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}
fn sha_ok(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn fixed_uuid(name: &'static str) -> Result<Uuid, CliError> {
    let id = parse_uuid(&required_env(name)?)?;
    if id.is_nil() {
        return Err(rejected());
    }
    Ok(id)
}
pub(super) fn mapping_ids() -> Result<(Uuid, Uuid, Uuid), CliError> {
    Ok((
        fixed_uuid("SLACKLOGGER_K22_PRINCIPAL_ID")?,
        fixed_uuid("SLACKLOGGER_K22_WORKSPACE_ID")?,
        fixed_uuid("SLACKLOGGER_K22_CHANNEL_ID")?,
    ))
}
pub(super) fn validate_target(team: &str, workspace: Uuid, channel: Uuid) -> Result<(), CliError> {
    let (_, w, c) = mapping_ids()?;
    if team != contract::TEAM || workspace != w || channel != c {
        return Err(rejected());
    }
    Ok(())
}
pub(super) fn validate_connection(
    options: &PgConnectOptions,
    role: DatabaseRole,
) -> Result<(), CliError> {
    let operation = if role == DatabaseRole::MigrationOwner {
        contract::Operation::Migrate
    } else {
        contract::Operation::Collect
    };
    contract::validate(&contract::Request {
        mode: Some(contract::MODE),
        operation,
        host: options.get_host(),
        port: options.get_port(),
        database: options.get_database(),
        username: options.get_username(),
        socket: options.get_socket().is_some(),
        team: contract::TEAM,
        channel: contract::CHANNEL,
        viewer: contract::VIEWER,
        api_port: contract::API_PORT,
        dev_ui: false,
        reviewed_restore: false,
        synthetic_slack_endpoint: false,
        manifest_pin: None,
    })
    .map_err(|_| rejected())
}
/// Invoked before binding API or reading Slack auth. Every API request separately
/// checks identity. Metadata changes between preflight and ingestion are also
/// checked by the transactional store; operators must not mutate grants online.
pub(super) async fn readiness(pool: &PgPool) -> Result<slacklogger::api::K22Scope, CliError> {
    readiness_for(pool, false).await
}

/// Collector-only entry; API and ledger callers keep the strict readiness gate.
pub(super) async fn collector_readiness(
    pool: &PgPool,
) -> Result<slacklogger::api::K22Scope, CliError> {
    readiness_for(pool, true).await
}

async fn readiness_for(
    pool: &PgPool,
    collector: bool,
) -> Result<slacklogger::api::K22Scope, CliError> {
    let (p, w, c) = mapping_ids()?;
    let expected_database = required_env("SLACKLOGGER_K22_DATABASE_TARGET_SHA256")?;
    if !sha_ok(&expected_database) {
        return Err(rejected());
    }
    let identity: Uuid = sqlx::query_scalar(
        "SELECT identity_id FROM ingestion_ledger_database_identity WHERE singleton",
    )
    .fetch_one(pool)
    .await
    .map_err(|_| CliError::Database)?;
    let identity_bytes = serde_json::to_vec(&("slacklogger.ledger.database.v1", identity))
        .map_err(|_| rejected())?;
    if hash(&identity_bytes) != expected_database {
        return Err(rejected());
    }
    // The fixed production database/role boundary is not a metadata parameter.
    let database_allowed: bool = sqlx::query_scalar(
        "SELECT current_database() = 'slacklogger_k22' AND current_user = 'slacklogger_app'
        AND NOT pg_has_role(current_user, 'slacklogger_owner', 'MEMBER')
        AND NOT EXISTS (SELECT 1 FROM pg_roles r WHERE (r.rolsuper OR r.rolbypassrls OR r.rolcreaterole OR r.rolcreatedb) AND pg_has_role(current_user, r.rolname, 'MEMBER'))")
        .fetch_one(pool).await.map_err(|_| CliError::Database)?;
    if !database_allowed {
        return Err(rejected());
    }
    let scope = slacklogger::production_readiness::MetadataScope {
        principal_id: p,
        workspace_id: w,
        channel_id: c,
        team_id: contract::TEAM,
        slack_channel_id: contract::CHANNEL,
        viewer: contract::VIEWER,
    };
    let allowed = if collector {
        slacklogger::production_readiness::collector_metadata_ready(pool, &scope).await
    } else {
        slacklogger::production_readiness::strict_metadata_ready(pool, &scope).await
    }
    .map_err(|_| CliError::Database)?;
    if !allowed {
        return Err(rejected());
    }
    Ok(slacklogger::api::K22Scope {
        principal_id: p,
        workspace_id: w,
        channel_id: c,
    })
}

/// Resolve every component relative to its already-open parent, rejecting
/// symlinks, '..', sockets/FIFOs, linked private metadata and checkout inputs.
/// Read-only originals may have stable archive hardlinks; callers verify SHA.
/// No directory enumeration, credential lookup, path logging or source writes.
fn read_file(path: &Path, limit: usize, private: bool) -> Result<Vec<u8>, CliError> {
    if !path.is_absolute() || limit == 0 {
        return Err(rejected());
    }
    let repo = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .ok_or_else(rejected)?;
    if path.starts_with(repo) {
        return Err(rejected());
    }
    let components: Vec<_> = path.components().collect();
    if components.len() < 2
        || components
            .iter()
            .skip(1)
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        return Err(rejected());
    }
    let mut directory = File::open("/").map_err(|_| rejected())?;
    for (i, component) in components.iter().enumerate().skip(1) {
        let Component::Normal(name) = component else {
            return Err(rejected());
        };
        use std::os::unix::ffi::OsStrExt;
        let name = CString::new(name.as_bytes()).map_err(|_| rejected())?;
        let final_component = i == components.len() - 1;
        let flags = libc::O_RDONLY
            | libc::O_CLOEXEC
            | libc::O_NOFOLLOW
            | libc::O_NONBLOCK
            | if final_component {
                0
            } else {
                libc::O_DIRECTORY
            };
        // SAFETY: owned parent FD and NUL-terminated single-component name.
        let fd = unsafe { libc::openat(directory.as_raw_fd(), name.as_ptr(), flags) };
        if fd < 0 {
            return Err(rejected());
        }
        // SAFETY: successful openat returns a new uniquely owned FD.
        let file = unsafe { File::from_raw_fd(fd) };
        if final_component {
            let before = file.metadata().map_err(|_| rejected())?;
            if !before.is_file()
                || before.nlink() < 1
                || (private && before.nlink() != 1)
                || before.len() > limit as u64
                || (private
                    && (before.mode() & 0o7777 != 0o600
                        || before.uid() != unsafe { libc::geteuid() }))
            {
                return Err(rejected());
            }
            if private {
                let parent = directory.metadata().map_err(|_| rejected())?;
                if parent.mode() & 0o7777 != 0o700 || parent.uid() != unsafe { libc::geteuid() } {
                    return Err(rejected());
                }
            }
            let mut bytes = Vec::new();
            (&file)
                .take(limit as u64 + 1)
                .read_to_end(&mut bytes)
                .map_err(|_| rejected())?;
            let after = file.metadata().map_err(|_| rejected())?;
            if bytes.len() > limit
                || bytes.len() as u64 != before.len()
                || before.len() != after.len()
                || before.mtime() != after.mtime()
                || before.mtime_nsec() != after.mtime_nsec()
                || before.ctime() != after.ctime()
                || before.ctime_nsec() != after.ctime_nsec()
                || after.nlink() != before.nlink()
            {
                return Err(rejected());
            }
            return Ok(bytes);
        }
        directory = file;
    }
    Err(rejected())
}
fn read_pinned(path: &Path, pin: &str, limit: usize) -> Result<Vec<u8>, CliError> {
    if !sha_ok(pin) {
        return Err(rejected());
    }
    let bytes = read_file(path, limit, true)?;
    if hash(&bytes) != pin {
        return Err(rejected());
    }
    Ok(bytes)
}
#[allow(clippy::too_many_arguments)]
pub(super) async fn ledger_import(
    manifest_path: &Path,
    manifest_sha: &str,
    pin_path: &Path,
    pin_sha: &str,
    locator_path: &Path,
    locator_sha: &str,
    unit_index: i64,
    attempt_id: Uuid,
    observed_at: &str,
    initial_k22: bool,
) -> Result<(), CliError> {
    if !active() || unit_index < 1 || attempt_id.is_nil() {
        return Err(rejected());
    }
    let doc: PinDocument = serde_json::from_slice(&read_pinned(pin_path, pin_sha, METADATA_LIMIT)?)
        .map_err(|_| rejected())?;
    validate_target(&doc.source_team_id, doc.workspace_id, doc.channel_id)?;
    let pin = LedgerManifestPin {
        manifest_file_sha256: manifest_sha.into(),
        source_manifest_sha256: doc.source_manifest_sha256,
        source_team_id: doc.source_team_id,
        workspace_id: doc.workspace_id,
        channel_id: doc.channel_id,
        database_target_sha256: doc.database_target_sha256,
        mapping_revision: doc.mapping_revision,
        mapping_evidence_sha256: doc.mapping_evidence_sha256,
        approved_source_sha256: doc.approved_source_sha256,
    };
    let manifest = LedgerImportManifest::parse_pinned(
        &read_pinned(manifest_path, manifest_sha, METADATA_LIMIT)?,
        &pin,
    )
    .map_err(|_| rejected())?;
    if initial_k22
        && (manifest.batch().unit_count != 96 || manifest.batch().observation_count != 1777)
    {
        return Err(rejected());
    }
    let locators: LocatorDocument =
        serde_json::from_slice(&read_pinned(locator_path, locator_sha, METADATA_LIMIT)?)
            .map_err(|_| rejected())?;
    if locators.revision != "ledger-native-locators-v1"
        || locators.entries.len() != manifest.units().len()
    {
        return Err(rejected());
    }
    let mut seen = BTreeSet::new();
    for locator in &locators.entries {
        let unit = manifest
            .units()
            .iter()
            .find(|u| u.unit_index == locator.unit_index)
            .ok_or_else(rejected)?;
        if !seen.insert(locator.unit_index) || locator.source_sha256 != unit.original_source_sha256
        {
            return Err(rejected());
        }
    }
    let unit = manifest
        .units()
        .iter()
        .find(|u| u.unit_index == unit_index)
        .ok_or_else(rejected)?;
    let locator = locators
        .entries
        .iter()
        .find(|l| l.unit_index == unit_index)
        .ok_or_else(rejected)?;
    let bytes = read_file(&locator.path, SOURCE_LIMIT, false)?;
    if hash(&bytes) != unit.original_source_sha256 {
        return Err(rejected());
    }
    let parser = ImportParser::new(&manifest.batch().parser_revision).map_err(|_| rejected())?;
    let provenance = ImportProvenance::new("k22-pinned-ledger", observed_at, SourceKind::Import)
        .map_err(|_| rejected())?;
    let store = connect_store_with_provider(None).await?;
    if store
        .ledger_database_target_sha256()
        .await
        .map_err(|_| CliError::Database)?
        != pin.database_target_sha256
    {
        return Err(rejected());
    }
    let (_report, receipt) = manifest
        .run_unit(
            &pin,
            store,
            LedgerManifestUnitRun {
                unit_index,
                attempt_id,
                bytes: &bytes,
                parser: &parser,
                provenance,
                options: OfflineImportOptions::default(),
            },
        )
        .await
        .map_err(|_| {
            CliError::Runtime("k22 ledger import failed; reconcile DB attempt before retry")
        })?;
    println!(
        "ledger-import: committed=true complete={} records={}",
        receipt.complete,
        receipt.records.len()
    );
    if !receipt.complete {
        return Err(CliError::Runtime(
            "k22 ledger receipt contains held records",
        ));
    }
    Ok(())
}

/// Keep the legacy command boundary with the shared latest-receipt accounting.
pub(super) async fn ledger_status(batch_id: Uuid, initial_k22: bool) -> Result<(), CliError> {
    crate::public_import_runtime::legacy_ledger_status(batch_id, initial_k22).await
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> PathBuf {
        let path = env::temp_dir().join(format!(
            "slacklogger-k22-locator-synthetic-{}",
            Uuid::new_v4()
        ));
        fs::create_dir(&path).expect("synthetic directory");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700))
            .expect("synthetic permissions");
        path.canonicalize().expect("synthetic canonical directory")
    }
    fn file(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
        let p = dir.join(name);
        fs::write(&p, bytes).expect("synthetic write");
        fs::set_permissions(&p, fs::Permissions::from_mode(0o600)).expect("synthetic permissions");
        p
    }
    #[test]
    fn production_dispatch_keeps_d0_commands_closed() {
        for command in ["seed-demo", "ingest-fixture", "slack-probe"] {
            let args = if command == "slack-probe" {
                vec!["slacklogger", command, "--team-id", contract::TEAM]
            } else {
                vec!["slacklogger", command]
            };
            let cli = Cli::try_parse_from(args).expect("synthetic CLI");
            assert!(validate_command_mode(Some(contract::MODE), &cli.command).is_err());
            assert!(validate_command_mode(Some("d0"), &cli.command).is_ok());
        }
        let cli = Cli::try_parse_from(["slacklogger", "migrate"]).expect("synthetic CLI");
        assert!(validate_command_mode(Some(contract::MODE), &cli.command).is_ok());
        assert!(validate_command_mode(Some("production"), &cli.command).is_err());
        let cli = Cli::try_parse_from([
            "slacklogger",
            "ledger-status",
            "--batch-id",
            "00000000-0000-0000-0000-000000000001",
        ])
        .expect("synthetic status CLI");
        assert!(validate_command_mode(Some(contract::MODE), &cli.command).is_ok());
        assert!(validate_command_mode(Some("d0"), &cli.command).is_err());
    }
    #[test]
    fn production_database_options_reject_test_and_owner_for_app() {
        let app = PgConnectOptions::new()
            .host("127.0.0.1")
            .port(55434)
            .database("slacklogger_k22")
            .username("slacklogger_app");
        assert!(validate_connection(&app, DatabaseRole::Application).is_ok());
        assert!(validate_connection(&app, DatabaseRole::MigrationOwner).is_err());
        assert!(validate_connection(&app.clone().port(55435), DatabaseRole::Application).is_err());
        assert!(
            validate_connection(
                &app.clone().database("slacklogger_test"),
                DatabaseRole::Application
            )
            .is_err()
        );
        assert!(validate_database_options(&app, DatabaseRole::Application).is_err());
        assert!(
            validate_connection(
                &app.username("slacklogger_owner"),
                DatabaseRole::MigrationOwner
            )
            .is_ok()
        );
    }
    #[test]
    fn pinned_private_file_reads_exact_bytes() {
        let dir = fixture();
        let p = file(&dir, "metadata.json", b"synthetic metadata");
        assert!(read_pinned(&p, &hash(b"synthetic metadata"), 64).is_ok());
        assert!(read_pinned(&p, &"a".repeat(64), 64).is_err());
        assert!(read_pinned(&p, &hash(b"synthetic metadata"), 2).is_err());
    }
    #[test]
    fn original_read_is_bounded_and_regular() {
        let dir = fixture();
        let p = file(&dir, "source.json", b"[]");
        assert!(read_file(&p, 2, false).is_ok());
        assert!(read_file(&p, 1, false).is_err());
        assert!(read_file(&dir, 64, false).is_err());
        assert!(read_file(Path::new("relative.json"), 64, false).is_err());
        assert!(read_file(&dir.join("../missing"), 64, false).is_err());
        assert!(read_file(Path::new("/dev/null"), 64, false).is_err());
    }
    #[test]
    fn symlinks_rejected_and_original_hardlinks_remain_readonly() {
        use std::os::unix::fs::symlink;
        let dir = fixture();
        let p = file(&dir, "original", b"synthetic");
        let link = dir.join("symlink");
        symlink(&p, &link).expect("synthetic link");
        assert!(read_file(&link, 64, false).is_err());
        let parent = dir.join("linked-parent");
        symlink(&dir, &parent).expect("synthetic parent link");
        assert!(read_file(&parent.join("original"), 64, false).is_err());
        fs::hard_link(&p, dir.join("hardlink")).expect("synthetic hardlink");
        assert!(read_file(&p, 64, false).is_ok());
        assert!(read_file(&p, 64, true).is_err());
        assert!(read_pinned(&p, &hash(b"synthetic"), 64).is_err());
        let before = fs::metadata(&p).expect("synthetic before");
        let bytes = read_file(&p, 64, false).expect("synthetic readonly hardlink");
        assert_eq!(hash(&bytes), hash(b"synthetic"));
        let after = fs::metadata(&p).expect("synthetic after");
        assert_eq!(
            (
                before.len(),
                before.mtime_nsec(),
                before.ctime_nsec(),
                before.nlink()
            ),
            (
                after.len(),
                after.mtime_nsec(),
                after.ctime_nsec(),
                after.nlink()
            )
        );
    }
    #[test]
    fn private_metadata_permissions_are_required() {
        let dir = fixture();
        let p = file(&dir, "pin.json", b"{}");
        fs::set_permissions(&p, fs::Permissions::from_mode(0o644)).expect("synthetic chmod");
        assert!(read_file(&p, 64, true).is_err());
        assert!(read_file(&p, 64, false).is_ok());
        fs::set_permissions(&p, fs::Permissions::from_mode(0o600)).expect("synthetic chmod");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).expect("synthetic chmod");
        assert!(read_file(&p, 64, true).is_err());
    }
    #[test]
    fn checkout_input_and_unknown_metadata_are_rejected() {
        assert!(
            read_file(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("Cargo.toml")
                    .as_path(),
                4096,
                false
            )
            .is_err()
        );
        assert!(
            serde_json::from_slice::<LocatorDocument>(
                br#"{"revision":"ledger-native-locators-v1","entries":[],"unknown":true}"#
            )
            .is_err()
        );
        assert!(serde_json::from_slice::<LocatorDocument>(br#"{"revision":"ledger-native-locators-v1","entries":[{"unit_index":1,"source_sha256":"a","path":"/tmp/synthetic","unknown":true}]}"#).is_err());
    }
}
