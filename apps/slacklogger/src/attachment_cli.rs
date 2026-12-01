//! `slacklogger-attachments --config /absolute/config.json <command>`.
//!
//! - `import --source DIR [--only IDS]` installs encrypted objects prepared off
//!   this machine, reads each one back with the service identity, records it in
//!   the ledger and publishes current versions. When the collector has reset a
//!   published file row, the same ciphertext is published again under a new
//!   reference. It can be run again safely and never deletes anything. It first
//!   renews an OpenBao periodic token.
//! - `link-unresolved --list FILE [--apply]` creates the file rows of saved
//!   attachments that messages list only as unresolved, links them to those
//!   messages and labels references that have no content. Without `--apply`
//!   every change is rolled back. A later `import` publishes the linked files.
//!   It needs the grants of `attachments_link_grants.sql`.
//! - `verify` reads back every ledger object and counts files without a row.
//! - `list` prints the ledger as JSON lines for checking a copy elsewhere.
//! - `skip-ids` prints the Slack file IDs whose current version is stored.
//! - `refetch-ids` prints the Slack file IDs whose size changed after they were
//!   published, so no stored version fits. They need to be fetched again.
//! - `extract --object-ref UUID` writes one verified plaintext to stdout.
//! - `token-status` prints how long the secret store token remains valid.
//! - `prune-access-log` removes delivery log rows older than one year.
//!
//! Reports contain counts and categories only. `list`, `skip-ids` and
//! `refetch-ids` print identifiers and are meant to be piped, not logged.
//!
//! The config is strict JSON in an owner-only 0600 file:
//! `{"version":1,"database_url_file":…,"workspace_id":…,"object_root":…,
//! "key_version":…,"max_plaintext_bytes":…,"key":…}`. `max_plaintext_bytes` is
//! optional and defaults to 2 GiB; `key` is described in `attachment_key`.
//!
//! Exit codes: 0 success, 1 runtime failure, 2 usage or configuration,
//! 3 a check did not pass.

use crate::{
    attachment_key::{KeyDocument, KeySource},
    browser_runtime::{Database, check_environment, read_private_file},
};
use archive_adapters::{
    PgStore,
    attachments::{
        FileObject, FileObjectFacts, HoldReason, ImportFileRow, LinkOutcome, MAX_FILE_OBJECT_PAGE,
        NewFileObject, ObjectOrigin, Registration, UnavailableOutcome, UnavailableReason,
        UnresolvedAvailability,
    },
};
use archive_core::{FileInput, normalize_file_name, normalize_mime_type};
use archive_objects::{
    ContentKind, ExpectedObject, Installed, ObjectLimits, ObjectRoot, ObjectStoreError,
    SealedObject, X25519Identity, inspect_ciphertext,
};
use chrono::Duration;
use clap::{Parser, Subcommand};
use serde::{Deserialize, Serialize};
use sqlx::postgres::PgPoolOptions;
use std::{
    collections::{BTreeSet, HashSet},
    ffi::OsString,
    fs::File,
    io::{BufRead, BufReader, IsTerminal, Read, Write},
    path::{Path, PathBuf},
    process::ExitCode,
};
use uuid::Uuid;

const IMPORT_SCHEMA: &str = "slacklogger-attachment-import/1";
const LINK_SCHEMA: &str = "slacklogger-attachment-link/1";
const LABEL_BATCH: usize = 500;
const LIST_SCHEMA: &str = "slacklogger-attachment-list/1";
const CRYPTO_FORMAT: &str = "age-v1";
const CONFIG_LIMIT: usize = 16 * 1024;
const DATABASE_LIMIT: usize = 8192;
const MAX_IMPORT_LIST_BYTES: u64 = 256 * 1024 * 1024;
const MAX_IMPORT_LINE_BYTES: usize = 4096;
const MAX_IMPORT_ENTRIES: usize = 200_000;
const WORKER_ID: &str = "slacklogger-attachments";

/// Safe categories only: no paths, identifiers or source errors.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum CliError {
    #[error("attachments_configuration_invalid")]
    Configuration,
    #[error("attachments_key_unavailable")]
    Key,
    #[error("attachments_database_unavailable")]
    Database,
    #[error("attachments_object_root_invalid")]
    ObjectRoot,
    #[error("attachments_import_list_invalid")]
    ImportList,
    #[error("attachments_object_not_found")]
    NotFound,
    #[error("attachments_object_invalid")]
    Object,
    #[error("attachments_output_failed")]
    Output,
    #[error("attachments_stdout_is_a_terminal")]
    Terminal,
}

impl CliError {
    fn exit_code(self) -> u8 {
        match self {
            Self::Configuration | Self::ImportList | Self::Terminal => 2,
            Self::Object => 3,
            _ => 1,
        }
    }
}

#[derive(Parser)]
#[command(name = "slacklogger-attachments")]
struct Cli {
    /// Absolute path of the owner-only JSON configuration.
    #[arg(long)]
    config: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Install, check and publish prepared encrypted objects.
    Import {
        /// Directory holding `import.jsonl` and `objects/`.
        #[arg(long)]
        source: PathBuf,
        /// Process only these Slack file IDs, one per line.
        #[arg(long)]
        only: Option<PathBuf>,
    },
    /// Link saved attachments to messages that list them as unresolved.
    LinkUnresolved {
        /// The list of saved files and labels.
        #[arg(long)]
        list: PathBuf,
        /// Commit the changes. Without it they are only counted.
        #[arg(long)]
        apply: bool,
    },
    /// Read back every ledger object and record the ones that match.
    Verify,
    /// Print the ledger as JSON lines for checking a copy.
    List,
    /// Print the Slack file IDs whose current version is stored.
    SkipIds,
    /// Print the Slack file IDs to fetch again because their size changed.
    RefetchIds,
    /// Write the verified content of one object to standard output.
    Extract {
        #[arg(long)]
        object_ref: Uuid,
    },
    /// Print the remaining time of the secret store token.
    TokenStatus,
    /// Remove delivery log rows older than one year.
    PruneAccessLog,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigDocument {
    version: u32,
    database_url_file: PathBuf,
    workspace_id: String,
    object_root: PathBuf,
    key_version: String,
    #[serde(default)]
    max_plaintext_bytes: Option<u64>,
    key: KeyDocument,
}

struct Config {
    database_url_file: PathBuf,
    workspace_id: Uuid,
    object_root: PathBuf,
    key_version: String,
    limits: ObjectLimits,
    key: KeySource,
}

fn load_config(path: &Path) -> Result<Config, CliError> {
    check_environment().map_err(|_| CliError::Configuration)?;
    let bytes = read_private_file(path, CONFIG_LIMIT).map_err(|_| CliError::Configuration)?;
    let document: ConfigDocument =
        serde_json::from_slice(&bytes).map_err(|_| CliError::Configuration)?;
    let workspace_id = canonical_uuid(&document.workspace_id).ok_or(CliError::Configuration)?;
    if document.version != 1
        || !document.object_root.is_absolute()
        || !key_version_label(&document.key_version)
    {
        return Err(CliError::Configuration);
    }
    let limits = document
        .max_plaintext_bytes
        .map(ObjectLimits::for_plaintext)
        .unwrap_or_default();
    Ok(Config {
        database_url_file: document.database_url_file,
        workspace_id,
        object_root: document.object_root,
        key_version: document.key_version,
        limits,
        key: KeySource::parse(document.key).map_err(|_| CliError::Configuration)?,
    })
}

/// The same label rule as the `file_objects.key_version` constraint.
pub(crate) fn key_version_label(value: &str) -> bool {
    let bytes = value.as_bytes();
    (1..=64).contains(&bytes.len())
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"._-".contains(byte))
}

fn canonical_uuid(value: &str) -> Option<Uuid> {
    Uuid::parse_str(value)
        .ok()
        .filter(|id| !id.is_nil() && id.hyphenated().to_string() == value)
}

async fn connect(config: &Config) -> Result<PgStore, CliError> {
    let bytes = read_private_file(&config.database_url_file, DATABASE_LIMIT)
        .map_err(|_| CliError::Configuration)?;
    let options = Database::parse(&bytes)
        .and_then(|database| database.options())
        .map_err(|_| CliError::Configuration)?
        .application_name("slacklogger-attachments");
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect_with(options)
        .await
        .map_err(|_| CliError::Database)?;
    // The importer never issues pagination cursors; a process-local key
    // satisfies the store's contract.
    let cursor_key = [Uuid::new_v4().into_bytes(), Uuid::new_v4().into_bytes()].concat();
    PgStore::new(pool, cursor_key).map_err(|_| CliError::Database)
}

fn object_root(config: &Config) -> Result<ObjectRoot, CliError> {
    ObjectRoot::open(&config.object_root, config.limits).map_err(|_| CliError::ObjectRoot)
}

async fn identity(config: &Config) -> Result<X25519Identity, CliError> {
    config.key.load().await.map_err(|_| CliError::Key)
}

// ---------- import list ----------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ImportHeader {
    schema: String,
    key_version: String,
    ok_file_ids: usize,
    objects: usize,
    unavailable: usize,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum ImportLine {
    Object(ObjectLine),
    Unavailable {
        slack_file_id: String,
        reason: String,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ObjectLine {
    object_ref: String,
    slack_file_id: Option<String>,
    origin: String,
    content_bytes: u64,
    content_sha256: String,
    object_bytes: u64,
    object_sha256: String,
}

struct PreparedObject {
    object_id: Uuid,
    slack_file_id: Option<String>,
    origin: ObjectOrigin,
    expected: ExpectedObject,
}

struct ImportList {
    objects: Vec<PreparedObject>,
    unavailable: Vec<(String, UnavailableReason)>,
}

fn slack_file_id(value: &str) -> bool {
    (1..=64).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

fn sha256_hex(value: &str) -> Option<[u8; 32]> {
    let bytes = value.as_bytes();
    if bytes.len() != 64
        || !bytes
            .iter()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte))
    {
        return None;
    }
    let mut digest = [0_u8; 32];
    for (index, byte) in digest.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&value[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(digest)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// One bounded line without its newline. `None` at the end of the input.
fn bounded_line(reader: &mut impl BufRead) -> Result<Option<Vec<u8>>, CliError> {
    let mut line = Vec::new();
    let read = reader
        .take(MAX_IMPORT_LINE_BYTES as u64 + 1)
        .read_until(b'\n', &mut line)
        .map_err(|_| CliError::ImportList)?;
    if read == 0 {
        return Ok(None);
    }
    // Every line must be complete, so a truncated transfer is detected.
    if line.pop() != Some(b'\n') {
        return Err(CliError::ImportList);
    }
    Ok(Some(line))
}

/// Parse and cross-check the whole list before anything is changed.
fn parse_import_list(reader: impl Read, key_version: &str) -> Result<ImportList, CliError> {
    let mut reader = BufReader::new(reader.take(MAX_IMPORT_LIST_BYTES));
    let header = bounded_line(&mut reader)?.ok_or(CliError::ImportList)?;
    let header: ImportHeader = serde_json::from_slice(&header).map_err(|_| CliError::ImportList)?;
    if header.schema != IMPORT_SCHEMA
        || header.key_version != key_version
        || header.objects.saturating_add(header.unavailable) > MAX_IMPORT_ENTRIES
    {
        return Err(CliError::ImportList);
    }
    let mut list = ImportList {
        objects: Vec::new(),
        unavailable: Vec::new(),
    };
    let mut object_ids = HashSet::new();
    let mut current = HashSet::new();
    let mut unavailable = HashSet::new();
    while let Some(line) = bounded_line(&mut reader)? {
        if list.objects.len() + list.unavailable.len() >= MAX_IMPORT_ENTRIES {
            return Err(CliError::ImportList);
        }
        match serde_json::from_slice(&line).map_err(|_| CliError::ImportList)? {
            ImportLine::Object(line) => {
                let object_id = canonical_uuid(&line.object_ref).ok_or(CliError::ImportList)?;
                let origin = ObjectOrigin::parse(&line.origin).ok_or(CliError::ImportList)?;
                // The fetch records have no file ID; a quarantined body may
                // have none.
                let named = match line.slack_file_id.as_deref() {
                    Some(id) => origin != ObjectOrigin::Manifest && slack_file_id(id),
                    None => matches!(origin, ObjectOrigin::Manifest | ObjectOrigin::Quarantine),
                };
                if !object_ids.insert(object_id) || !named {
                    return Err(CliError::ImportList);
                }
                // One Slack file has at most one current version.
                if origin == ObjectOrigin::Fetched
                    && !current.insert(line.slack_file_id.clone().unwrap_or_default())
                {
                    return Err(CliError::ImportList);
                }
                list.objects.push(PreparedObject {
                    object_id,
                    slack_file_id: line.slack_file_id,
                    origin,
                    expected: ExpectedObject {
                        content_bytes: line.content_bytes,
                        content_sha256: sha256_hex(&line.content_sha256)
                            .ok_or(CliError::ImportList)?,
                        object_bytes: line.object_bytes,
                        object_sha256: sha256_hex(&line.object_sha256)
                            .ok_or(CliError::ImportList)?,
                    },
                });
            }
            ImportLine::Unavailable {
                slack_file_id: id,
                reason,
            } => {
                let reason = UnavailableReason::parse(&reason).ok_or(CliError::ImportList)?;
                if !slack_file_id(&id) || !unavailable.insert(id.clone()) {
                    return Err(CliError::ImportList);
                }
                list.unavailable.push((id, reason));
            }
        }
    }
    if list.objects.len() != header.objects
        || list.unavailable.len() != header.unavailable
        || current.len() != header.ok_file_ids
        || !current.is_disjoint(&unavailable)
    {
        return Err(CliError::ImportList);
    }
    Ok(list)
}

fn read_only_list(path: &Path) -> Result<BTreeSet<String>, CliError> {
    let bytes = read_private_file(path, 4 * 1024 * 1024).map_err(|_| CliError::ImportList)?;
    let text = std::str::from_utf8(&bytes).map_err(|_| CliError::ImportList)?;
    let ids: BTreeSet<String> = text.lines().map(str::to_owned).collect();
    if ids.is_empty() || !ids.iter().all(|id| slack_file_id(id)) {
        return Err(CliError::ImportList);
    }
    Ok(ids)
}

// ---------- import ----------

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ImportReport {
    pub objects: usize,
    pub installed: usize,
    pub already_installed: usize,
    pub registered: usize,
    pub already_registered: usize,
    pub failed: usize,
    /// Distinct Slack files with a current version in this run.
    pub current_files: usize,
    pub ready: usize,
    pub held_no_file_row: usize,
    pub held_unresolved: usize,
    pub held_not_ready: usize,
    /// Released earlier, no longer the file's published object, and the row
    /// cannot take this content: its size changed, or it is gone, purged or
    /// published with other content. Reported without failing the run.
    pub detached: usize,
    /// Published again under a new reference after the row was reset. These
    /// are also counted in `ready`.
    pub republished: usize,
    pub other_held: usize,
    pub unavailable_marked: usize,
    pub unavailable_already_stored: usize,
    pub unavailable_no_file_row: usize,
    /// Requested IDs that the list does not contain.
    pub not_listed: usize,
}

impl ImportReport {
    pub fn held_current(&self) -> usize {
        self.held_no_file_row + self.held_unresolved + self.held_not_ready
    }

    /// Every current file is published, held or detached, and nothing failed.
    pub fn passed(&self) -> bool {
        self.failed == 0
            && self.not_listed == 0
            && self.current_files == self.ready + self.held_current() + self.detached
    }

    fn lines(&self) -> String {
        format!(
            "import: objects={} installed={} already_installed={} registered={} \
             already_registered={} failed={}\n\
             import: current_files={} ready={} held_no_file_row={} held_unresolved={} \
             held_not_ready={} detached={} republished={}\n\
             import: other_objects_held={}\n\
             import: unavailable_marked={} unavailable_already_stored={} \
             unavailable_no_file_row={}\n\
             import: not_listed={} result={}\n",
            self.objects,
            self.installed,
            self.already_installed,
            self.registered,
            self.already_registered,
            self.failed,
            self.current_files,
            self.ready,
            self.held_no_file_row,
            self.held_unresolved,
            self.held_not_ready,
            self.detached,
            self.republished,
            self.other_held,
            self.unavailable_marked,
            self.unavailable_already_stored,
            self.unavailable_no_file_row,
            self.not_listed,
            if self.passed() { "pass" } else { "fail" }
        )
    }
}

struct Importer {
    store: PgStore,
    root: ObjectRoot,
    identity: X25519Identity,
    workspace_id: Uuid,
    key_version: String,
}

/// What happened to one listed current version.
enum Outcome {
    Ready,
    Held(HoldReason),
    Detached,
    Failed,
}

fn size_differs(row: &ImportFileRow, object: &PreparedObject) -> bool {
    row.size_bytes
        .is_some_and(|size| u64::try_from(size) != Ok(object.expected.content_bytes))
}

/// Where the list's source directory holds one ciphertext.
fn listed_path(source: &Path, object_id: Uuid) -> PathBuf {
    let name = object_id.to_string();
    source
        .join("objects")
        .join(&name[..2])
        .join(format!("{name}.age"))
}

impl Importer {
    /// For an object already in the ledger with the same facts, check the
    /// stored ciphertext only; `verify` reads contents back. `None` means the
    /// object is new or has other facts.
    async fn registered(&self, object: &PreparedObject) -> Result<Option<FileObject>, CliError> {
        Ok(self
            .store
            .file_object(self.workspace_id, &object.object_id.to_string())
            .await
            .map_err(|_| CliError::Database)?
            .filter(|row| {
                row.origin == object.origin
                    && row.slack_file_id == object.slack_file_id
                    && row.facts.key_version == self.key_version
                    && expected_object(&row.facts) == object.expected
            }))
    }

    async fn stored_matches(&self, object: &PreparedObject) -> Result<bool, CliError> {
        let root = self.root.clone();
        let (workspace_id, object_id, expected) =
            (self.workspace_id, object.object_id, object.expected);
        tokio::task::spawn_blocking(move || {
            root.check_installed(
                workspace_id,
                object_id,
                expected.object_bytes,
                expected.object_sha256,
            )
            .unwrap_or(false)
        })
        .await
        .map_err(|_| CliError::Object)
    }

    /// Copy the ciphertext into the object root and read it back completely
    /// with the service identity. `None` means the object did not match.
    async fn install(
        &self,
        ciphertext: PathBuf,
        object: &PreparedObject,
    ) -> Result<Option<(Installed, SealedObject)>, CliError> {
        let (root, identity) = (self.root.clone(), self.identity.clone());
        let (workspace_id, object_id, expected) =
            (self.workspace_id, object.object_id, object.expected);
        let checked = tokio::task::spawn_blocking(move || {
            let installed = root.install(
                workspace_id,
                object_id,
                &ciphertext,
                expected.object_bytes,
                expected.object_sha256,
            )?;
            let facts = inspect_ciphertext(
                &root.object_path(workspace_id, object_id),
                &identity,
                root.limits(),
            )?;
            if facts.expected() != expected {
                return Err(ObjectStoreError::PlaintextMetadataMismatch);
            }
            Ok((installed, facts))
        })
        .await
        .map_err(|_| CliError::Object)?;
        Ok(checked.ok())
    }

    /// Record an installed object held. `None` means the ledger refused it.
    async fn record(
        &self,
        object: &PreparedObject,
        hold: HoldReason,
        facts: &SealedObject,
    ) -> Result<Option<Registration>, CliError> {
        let object_ref = object.object_id.to_string();
        let registration = self
            .store
            .register_file_object(&NewFileObject {
                workspace_id: self.workspace_id,
                object_ref: object_ref.clone(),
                slack_file_id: object.slack_file_id.clone(),
                origin: object.origin,
                hold,
                facts: FileObjectFacts {
                    content_bytes: facts.content_bytes,
                    content_sha256: facts.content_sha256,
                    content_kind: facts.content_kind.as_str().to_owned(),
                    object_bytes: facts.object_bytes,
                    object_sha256: facts.object_sha256,
                    crypto_format: CRYPTO_FORMAT.to_owned(),
                    key_version: self.key_version.clone(),
                },
            })
            .await;
        let registration = match registration {
            Ok(registration) => registration,
            Err(archive_core::ArchiveError::InvalidInput(_)) => return Ok(None),
            Err(_) => return Err(CliError::Database),
        };
        self.store
            .mark_file_object_verified(self.workspace_id, &object_ref)
            .await
            .map_err(|_| CliError::Database)?;
        Ok(Some(registration))
    }

    async fn ledger_row(&self, object_ref: &str) -> Result<Option<FileObject>, CliError> {
        self.store
            .file_object(self.workspace_id, object_ref)
            .await
            .map_err(|_| CliError::Database)
    }

    async fn initial_hold(&self, object: &PreparedObject) -> Result<HoldReason, CliError> {
        Ok(match object.origin {
            ObjectOrigin::Quarantine => HoldReason::Quarantined,
            ObjectOrigin::Superseded => HoldReason::Superseded,
            ObjectOrigin::Manifest => HoldReason::Manifest,
            ObjectOrigin::Fetched => {
                let id = object.slack_file_id.as_deref().unwrap_or_default();
                if self.row(id).await?.is_some() {
                    HoldReason::NotReady
                } else if self
                    .store
                    .has_unresolved_file_reference(self.workspace_id, id)
                    .await
                    .map_err(|_| CliError::Database)?
                {
                    HoldReason::Unresolved
                } else {
                    HoldReason::NoFileRow
                }
            }
        })
    }

    async fn row(&self, id: &str) -> Result<Option<ImportFileRow>, CliError> {
        self.store
            .import_file_row(self.workspace_id, id)
            .await
            .map_err(|_| CliError::Database)
    }

    /// Whether a ready row still pointed to content of an earlier size and is
    /// pending now. Only call this for an object of the row's current size.
    async fn reset_outdated(&self, row: &ImportFileRow) -> Result<bool, CliError> {
        self.store
            .reset_outdated_file_row(self.workspace_id, row.file_id)
            .await
            .map_err(|_| CliError::Database)
    }

    /// Publish a held current version, or keep it held with the reason.
    async fn publish(&self, object: &PreparedObject) -> Result<Outcome, CliError> {
        let id = object.slack_file_id.as_deref().unwrap_or_default();
        let object_ref = object.object_id.to_string();
        let Some(row) = self.row(id).await? else {
            let hold = self.initial_hold(object).await?;
            return self.hold(&object_ref, hold).await;
        };
        if row.state == "purged"
            || size_differs(&row, object)
            || (row.state == "ready" && !self.reset_outdated(&row).await?)
        {
            return self.hold(&object_ref, HoldReason::NotReady).await;
        }
        let Some(lease) = self
            .store
            .claim_file_download_job(
                self.workspace_id,
                row.file_id,
                WORKER_ID,
                Duration::seconds(60),
            )
            .await
            .map_err(|_| CliError::Database)?
        else {
            return self.hold(&object_ref, HoldReason::NotReady).await;
        };
        let completed = self
            .store
            .complete_file_download(
                lease.id,
                lease.lease_token,
                row.file_id,
                &object_ref,
                &object.expected.content_sha256,
                CRYPTO_FORMAT,
                &self.key_version,
            )
            .await
            .map_err(|_| CliError::Database)?;
        if completed {
            Ok(Outcome::Ready)
        } else {
            self.hold(&object_ref, HoldReason::NotReady).await
        }
    }

    async fn hold(&self, object_ref: &str, reason: HoldReason) -> Result<Outcome, CliError> {
        let held = self
            .store
            .set_file_object_hold(self.workspace_id, object_ref, reason)
            .await
            .map_err(|_| CliError::Database)?;
        if !held {
            return Err(CliError::Database);
        }
        Ok(Outcome::Held(reason))
    }

    /// A released object stays the file's content until the row is reset. A
    /// reset with deletion enabled retires the reference, and a retired
    /// reference is never published again, so the same ciphertext is published
    /// under a new one. A row that cannot take this content is left detached.
    async fn follow_released(
        &self,
        object: &PreparedObject,
        report: &mut ImportReport,
    ) -> Result<Outcome, CliError> {
        let id = object.slack_file_id.as_deref().unwrap_or_default();
        let Some(row) = self.row(id).await? else {
            return Ok(Outcome::Detached);
        };
        if row.state == "purged" || size_differs(&row, object) {
            return Ok(Outcome::Detached);
        }
        if row.state == "ready" && !self.reset_outdated(&row).await? {
            let Some(current) = row.object_ref else {
                return Ok(Outcome::Detached);
            };
            let same =
                current == object.object_id.to_string() || self.is_copy(&current, object).await?;
            return Ok(if same {
                Outcome::Ready
            } else {
                Outcome::Detached
            });
        }
        let Some(copy) = self.copy_of(object).await? else {
            return Ok(Outcome::Failed);
        };
        let outcome = self.publish(&copy).await?;
        if matches!(outcome, Outcome::Ready) {
            report.republished += 1;
        }
        Ok(outcome)
    }

    /// Whether a released ledger row holds the content of a listed object.
    async fn is_copy(&self, object_ref: &str, object: &PreparedObject) -> Result<bool, CliError> {
        Ok(self.ledger_row(object_ref).await?.is_some_and(|row| {
            row.hold.is_none()
                && row.origin == ObjectOrigin::Fetched
                && row.slack_file_id == object.slack_file_id
                && row.facts.content_bytes == object.expected.content_bytes
                && row.facts.content_sha256 == object.expected.content_sha256
        }))
    }

    /// A held copy of a released object: one left by an earlier attempt, or
    /// the stored ciphertext written again under a new reference. The original
    /// stays as it is. `None` means no matching copy could be made.
    async fn copy_of(&self, object: &PreparedObject) -> Result<Option<PreparedObject>, CliError> {
        let Some(original) = self.ledger_row(&object.object_id.to_string()).await? else {
            return Ok(None);
        };
        let id = object.slack_file_id.as_deref().unwrap_or_default();
        if let Some(held) = self
            .store
            .held_file_object(self.workspace_id, id, &original.facts)
            .await
            .map_err(|_| CliError::Database)?
        {
            let copy = PreparedObject {
                object_id: canonical_uuid(&held.object_ref).ok_or(CliError::Database)?,
                slack_file_id: held.slack_file_id,
                origin: ObjectOrigin::Fetched,
                expected: expected_object(&held.facts),
            };
            return Ok(self.stored_matches(&copy).await?.then_some(copy));
        }
        let copy = PreparedObject {
            object_id: Uuid::new_v4(),
            slack_file_id: object.slack_file_id.clone(),
            origin: ObjectOrigin::Fetched,
            expected: object.expected,
        };
        let stored = self.root.object_path(self.workspace_id, object.object_id);
        let Some((_, facts)) = self.install(stored, &copy).await? else {
            return Ok(None);
        };
        let registration = self.record(&copy, HoldReason::NotReady, &facts).await?;
        Ok(registration.map(|_| copy))
    }

    async fn import_object(
        &self,
        source: &Path,
        object: &PreparedObject,
        report: &mut ImportReport,
    ) -> Result<(), CliError> {
        let released = if let Some(row) = self.registered(object).await? {
            if !self.stored_matches(object).await? {
                report.failed += 1;
                return Ok(());
            }
            report.already_installed += 1;
            report.already_registered += 1;
            row.hold.is_none()
        } else {
            match self.register_new(source, object, report).await? {
                Some(released) => released,
                None => return Ok(()),
            }
        };
        if object.origin != ObjectOrigin::Fetched {
            report.other_held += 1;
            return Ok(());
        }
        let outcome = if released {
            self.follow_released(object, report).await?
        } else {
            self.publish(object).await?
        };
        match outcome {
            Outcome::Ready => report.ready += 1,
            Outcome::Held(HoldReason::NoFileRow) => report.held_no_file_row += 1,
            Outcome::Held(HoldReason::Unresolved) => report.held_unresolved += 1,
            Outcome::Held(_) => report.held_not_ready += 1,
            Outcome::Detached => report.detached += 1,
            Outcome::Failed => report.failed += 1,
        }
        Ok(())
    }

    /// Install, read back and record one object held. Returns whether the
    /// ledger already had it released, or `None` after counting a failure.
    async fn register_new(
        &self,
        source: &Path,
        object: &PreparedObject,
        report: &mut ImportReport,
    ) -> Result<Option<bool>, CliError> {
        let ciphertext = listed_path(source, object.object_id);
        let Some((installed, facts)) = self.install(ciphertext, object).await? else {
            report.failed += 1;
            return Ok(None);
        };
        match installed {
            Installed::New => report.installed += 1,
            Installed::AlreadyPresent => report.already_installed += 1,
        }
        let hold = self.initial_hold(object).await?;
        let Some(registration) = self.record(object, hold, &facts).await? else {
            report.failed += 1;
            return Ok(None);
        };
        Ok(Some(match registration {
            Registration::Created => {
                report.registered += 1;
                false
            }
            Registration::Existing(hold) => {
                report.already_registered += 1;
                hold.is_none()
            }
        }))
    }

    async fn run(
        &self,
        source: &Path,
        list: &ImportList,
        only: Option<&BTreeSet<String>>,
    ) -> Result<ImportReport, CliError> {
        let selected = |id: Option<&str>| match only {
            None => true,
            Some(only) => id.is_some_and(|id| only.contains(id)),
        };
        let mut report = ImportReport::default();
        let mut listed = BTreeSet::new();
        for object in list
            .objects
            .iter()
            .filter(|object| selected(object.slack_file_id.as_deref()))
        {
            listed.extend(object.slack_file_id.as_deref());
            report.objects += 1;
            if object.origin == ObjectOrigin::Fetched {
                report.current_files += 1;
            }
            self.import_object(source, object, &mut report).await?;
        }
        for (id, reason) in list.unavailable.iter().filter(|(id, _)| selected(Some(id))) {
            listed.insert(id.as_str());
            match self
                .store
                .mark_file_unavailable(self.workspace_id, id, *reason)
                .await
                .map_err(|_| CliError::Database)?
            {
                UnavailableOutcome::Marked => report.unavailable_marked += 1,
                UnavailableOutcome::AlreadyStored => report.unavailable_already_stored += 1,
                UnavailableOutcome::NoFileRow => report.unavailable_no_file_row += 1,
            }
        }
        report.not_listed = only.map_or(0, |only| {
            only.iter()
                .filter(|id| !listed.contains(id.as_str()))
                .count()
        });
        Ok(report)
    }
}

async fn import(
    config: &Config,
    source: &Path,
    only: Option<&Path>,
) -> Result<ImportReport, CliError> {
    let file = File::open(source.join("import.jsonl")).map_err(|_| CliError::ImportList)?;
    let list = parse_import_list(file, &config.key_version)?;
    let only = only.map(read_only_list).transpose()?;
    renew_token(config).await;
    let importer = Importer {
        root: object_root(config)?,
        identity: identity(config).await?,
        store: connect(config).await?,
        workspace_id: config.workspace_id,
        key_version: config.key_version.clone(),
    };
    importer.run(source, &list, only.as_ref()).await
}

// ---------- link unresolved references ----------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LinkHeader {
    schema: String,
    files: usize,
    labels: usize,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum LinkLine {
    File {
        slack_file_id: String,
        name: String,
        mime_type: Option<String>,
        size_bytes: u64,
    },
    Label {
        slack_file_id: String,
        availability: String,
    },
}

struct LinkList {
    files: Vec<FileInput>,
    /// Files whose name or type the collector would refuse.
    invalid: usize,
    labels: Vec<(UnresolvedAvailability, Vec<String>)>,
    listed_files: usize,
    listed_labels: usize,
}

/// Parse and cross-check the whole list before anything is changed.
fn parse_link_list(reader: impl Read) -> Result<LinkList, CliError> {
    let mut reader = BufReader::new(reader.take(MAX_IMPORT_LIST_BYTES));
    let header = bounded_line(&mut reader)?.ok_or(CliError::ImportList)?;
    let header: LinkHeader = serde_json::from_slice(&header).map_err(|_| CliError::ImportList)?;
    if header.schema != LINK_SCHEMA
        || header.files.saturating_add(header.labels) > MAX_IMPORT_ENTRIES
    {
        return Err(CliError::ImportList);
    }
    let mut list = LinkList {
        files: Vec::new(),
        invalid: 0,
        labels: [
            UnresolvedAvailability::FreePlanHidden,
            UnresolvedAvailability::Quarantined,
        ]
        .map(|availability| (availability, Vec::new()))
        .into(),
        listed_files: 0,
        listed_labels: 0,
    };
    // A file is saved or it has a label, never both.
    let mut seen = HashSet::new();
    while let Some(line) = bounded_line(&mut reader)? {
        if list.listed_files + list.listed_labels >= MAX_IMPORT_ENTRIES {
            return Err(CliError::ImportList);
        }
        let id = match serde_json::from_slice(&line).map_err(|_| CliError::ImportList)? {
            LinkLine::File {
                slack_file_id: id,
                name,
                mime_type,
                size_bytes,
            } => {
                list.listed_files += 1;
                let name = normalize_file_name(&name);
                // An empty type means the source did not know it.
                let mime_type = mime_type
                    .filter(|value| !value.trim().is_empty())
                    .map(|value| normalize_mime_type(&value))
                    .transpose();
                match (name, mime_type, i64::try_from(size_bytes)) {
                    (Ok(name), Ok(mime_type), Ok(size)) => list.files.push(FileInput {
                        slack_file_id: id.clone(),
                        name,
                        mime_type,
                        size: Some(size),
                    }),
                    _ => list.invalid += 1,
                }
                id
            }
            LinkLine::Label {
                slack_file_id: id,
                availability,
            } => {
                list.listed_labels += 1;
                let availability =
                    UnresolvedAvailability::parse(&availability).ok_or(CliError::ImportList)?;
                list.labels
                    .iter_mut()
                    .find(|(known, _)| *known == availability)
                    .ok_or(CliError::ImportList)?
                    .1
                    .push(id.clone());
                id
            }
        };
        if !slack_file_id(&id) || !seen.insert(id) {
            return Err(CliError::ImportList);
        }
    }
    if list.listed_files != header.files || list.listed_labels != header.labels {
        return Err(CliError::ImportList);
    }
    Ok(list)
}

#[derive(Default)]
struct LinkReport {
    apply: bool,
    files: usize,
    created: usize,
    existing: usize,
    links: u64,
    no_reference: usize,
    unchanged: usize,
    purged: usize,
    invalid: usize,
    failed: usize,
    labels: usize,
    free_plan_hidden_rows: u64,
    quarantined_rows: u64,
}

impl LinkReport {
    fn passed(&self) -> bool {
        self.failed == 0 && self.invalid == 0
    }

    fn lines(&self) -> String {
        format!(
            "link-unresolved: mode={} files={} created={} existing={} links={} \
             no_reference={} unchanged={} purged={} invalid={} failed={}\n\
             link-unresolved: labels={} free_plan_hidden_rows={} quarantined_rows={} \
             result={}\n",
            if self.apply { "apply" } else { "check" },
            self.files,
            self.created,
            self.existing,
            self.links,
            self.no_reference,
            self.unchanged,
            self.purged,
            self.invalid,
            self.failed,
            self.labels,
            self.free_plan_hidden_rows,
            self.quarantined_rows,
            if self.passed() { "pass" } else { "fail" }
        )
    }
}

/// Each file is its own transaction, so a run that stops can be repeated.
async fn link_unresolved(
    config: &Config,
    path: &Path,
    apply: bool,
) -> Result<LinkReport, CliError> {
    let file = File::open(path).map_err(|_| CliError::ImportList)?;
    let list = parse_link_list(file)?;
    let store = connect(config).await?;
    let mut report = LinkReport {
        apply,
        files: list.listed_files,
        invalid: list.invalid,
        labels: list.listed_labels,
        ..LinkReport::default()
    };
    // A missing grant or column stops the run before the first file.
    for (availability, ids) in &list.labels {
        for batch in ids.chunks(LABEL_BATCH) {
            let rows = store
                .label_unresolved_files(config.workspace_id, *availability, batch, apply)
                .await
                .map_err(|_| CliError::Database)?;
            match availability {
                UnresolvedAvailability::FreePlanHidden => report.free_plan_hidden_rows += rows,
                UnresolvedAvailability::Quarantined => report.quarantined_rows += rows,
            }
        }
    }
    let mut consecutive_failures = 0;
    for file in &list.files {
        match store
            .link_unresolved_file(config.workspace_id, file, apply)
            .await
        {
            Ok(outcome) => {
                consecutive_failures = 0;
                match outcome {
                    LinkOutcome::Linked { created, links } => {
                        if created {
                            report.created += 1;
                        } else {
                            report.existing += 1;
                        }
                        report.links += links;
                    }
                    LinkOutcome::NoReference => report.no_reference += 1,
                    LinkOutcome::Unchanged => report.unchanged += 1,
                    LinkOutcome::Purged => report.purged += 1,
                }
            }
            Err(_) => {
                report.failed += 1;
                consecutive_failures += 1;
                if consecutive_failures >= 5 {
                    return Err(CliError::Database);
                }
            }
        }
    }
    Ok(report)
}

// ---------- ledger commands ----------

async fn ledger(store: &PgStore, workspace_id: Uuid) -> Result<Vec<FileObject>, CliError> {
    let mut rows: Vec<FileObject> = Vec::new();
    loop {
        let after = rows.last().map(|row| row.object_ref.clone());
        let page = store
            .file_objects_page(workspace_id, after.as_deref(), MAX_FILE_OBJECT_PAGE)
            .await
            .map_err(|_| CliError::Database)?;
        let done = page.len() < MAX_FILE_OBJECT_PAGE as usize;
        rows.extend(page);
        if done {
            return Ok(rows);
        }
    }
}

fn expected_object(facts: &FileObjectFacts) -> ExpectedObject {
    ExpectedObject {
        content_bytes: facts.content_bytes,
        content_sha256: facts.content_sha256,
        object_bytes: facts.object_bytes,
        object_sha256: facts.object_sha256,
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct VerifyReport {
    pub rows: usize,
    pub ok: usize,
    pub missing: usize,
    pub mismatch: usize,
    /// Ciphertext files in the workspace directory that have no ledger row.
    pub files_without_row: usize,
    /// Other entries, such as an interrupted temporary file.
    pub other_entries: usize,
}

impl VerifyReport {
    pub fn passed(&self) -> bool {
        self.missing == 0 && self.mismatch == 0 && self.ok == self.rows
    }

    fn line(&self) -> String {
        format!(
            "verify: rows={} ok={} missing={} mismatch={} files_without_row={} \
             other_entries={} result={}\n",
            self.rows,
            self.ok,
            self.missing,
            self.mismatch,
            self.files_without_row,
            self.other_entries,
            if self.passed() { "pass" } else { "fail" }
        )
    }
}

/// Count entries under the workspace directory that the ledger does not name.
fn unlisted_entries(
    root: &ObjectRoot,
    workspace_id: Uuid,
    refs: &HashSet<String>,
) -> Result<(usize, usize), CliError> {
    let probe = root.object_path(workspace_id, Uuid::nil());
    let workspace = probe
        .parent()
        .and_then(Path::parent)
        .ok_or(CliError::ObjectRoot)?;
    let (mut files, mut other) = (0, 0);
    let shards = match std::fs::read_dir(workspace) {
        Ok(shards) => shards,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok((0, 0)),
        Err(_) => return Err(CliError::ObjectRoot),
    };
    for shard in shards {
        let shard = shard.map_err(|_| CliError::ObjectRoot)?;
        if !shard
            .file_type()
            .map_err(|_| CliError::ObjectRoot)?
            .is_dir()
        {
            other += 1;
            continue;
        }
        for entry in std::fs::read_dir(shard.path()).map_err(|_| CliError::ObjectRoot)? {
            let name = entry.map_err(|_| CliError::ObjectRoot)?.file_name();
            match name.to_str().and_then(|name| name.strip_suffix(".age")) {
                Some(object_ref) if canonical_uuid(object_ref).is_some() => {
                    if !refs.contains(object_ref) {
                        files += 1;
                    }
                }
                _ => other += 1,
            }
        }
    }
    Ok((files, other))
}

async fn verify(config: &Config) -> Result<VerifyReport, CliError> {
    let root = object_root(config)?;
    let identity = identity(config).await?;
    let store = connect(config).await?;
    let rows = ledger(&store, config.workspace_id).await?;
    let mut report = VerifyReport {
        rows: rows.len(),
        ..VerifyReport::default()
    };
    for row in &rows {
        let object_id = canonical_uuid(&row.object_ref).ok_or(CliError::Database)?;
        let path = root.object_path(config.workspace_id, object_id);
        let (identity, limits) = (identity.clone(), root.limits());
        let read =
            tokio::task::spawn_blocking(move || inspect_ciphertext(&path, &identity, limits))
                .await
                .map_err(|_| CliError::Object)?;
        match read {
            Ok(facts)
                if facts.expected() == expected_object(&row.facts)
                    && ContentKind::parse(&row.facts.content_kind) == Some(facts.content_kind) =>
            {
                store
                    .mark_file_object_verified(config.workspace_id, &row.object_ref)
                    .await
                    .map_err(|_| CliError::Database)?;
                report.ok += 1;
            }
            Err(ObjectStoreError::ObjectNotFound) => report.missing += 1,
            _ => report.mismatch += 1,
        }
    }
    let refs = rows.into_iter().map(|row| row.object_ref).collect();
    (report.files_without_row, report.other_entries) =
        unlisted_entries(&root, config.workspace_id, &refs)?;
    Ok(report)
}

#[derive(Serialize)]
struct ListHeader {
    schema: &'static str,
    objects: usize,
}

#[derive(Serialize)]
struct ListRow {
    /// Relative to the object root.
    path: String,
    origin: &'static str,
    slack_file_id: Option<String>,
    content_bytes: u64,
    content_sha256: String,
    object_bytes: u64,
    object_sha256: String,
}

fn write_json_line(output: &mut impl Write, value: &impl Serialize) -> Result<(), CliError> {
    serde_json::to_writer(&mut *output, value).map_err(|_| CliError::Output)?;
    output.write_all(b"\n").map_err(|_| CliError::Output)
}

async fn list(config: &Config, output: &mut impl Write) -> Result<(), CliError> {
    let store = connect(config).await?;
    let rows = ledger(&store, config.workspace_id).await?;
    write_json_line(
        output,
        &ListHeader {
            schema: LIST_SCHEMA,
            objects: rows.len(),
        },
    )?;
    for row in rows {
        let name = &row.object_ref;
        let shard = name.get(..2).ok_or(CliError::Database)?;
        write_json_line(
            output,
            &ListRow {
                path: format!("{}/{shard}/{name}.age", config.workspace_id),
                origin: row.origin.as_str(),
                slack_file_id: row.slack_file_id,
                content_bytes: row.facts.content_bytes,
                content_sha256: hex(&row.facts.content_sha256),
                object_bytes: row.facts.object_bytes,
                object_sha256: hex(&row.facts.object_sha256),
            },
        )?;
    }
    output.flush().map_err(|_| CliError::Output)
}

async fn skip_ids(config: &Config, output: &mut impl Write) -> Result<(), CliError> {
    let store = connect(config).await?;
    let ids: BTreeSet<String> = ledger(&store, config.workspace_id)
        .await?
        .into_iter()
        .filter(|row| row.origin == ObjectOrigin::Fetched)
        .filter_map(|row| row.slack_file_id)
        .collect();
    for id in ids {
        writeln!(output, "{id}").map_err(|_| CliError::Output)?;
    }
    output.flush().map_err(|_| CliError::Output)
}

async fn refetch_ids(config: &Config, output: &mut impl Write) -> Result<(), CliError> {
    let ids = connect(config)
        .await?
        .refetch_file_ids(config.workspace_id)
        .await
        .map_err(|_| CliError::Database)?;
    for id in ids {
        writeln!(output, "{id}").map_err(|_| CliError::Output)?;
    }
    output.flush().map_err(|_| CliError::Output)
}

/// Stream one object. The last chunk is written only after the whole content
/// matched, so any failure leaves the output short and exits non-zero.
async fn extract(config: &Config, object_ref: Uuid, to_terminal: bool) -> Result<(), CliError> {
    if to_terminal {
        return Err(CliError::Terminal);
    }
    let root = object_root(config)?;
    let identity = identity(config).await?;
    let store = connect(config).await?;
    let row = store
        .file_object(config.workspace_id, &object_ref.to_string())
        .await
        .map_err(|_| CliError::Database)?
        .ok_or(CliError::NotFound)?;
    let workspace_id = config.workspace_id;
    tokio::task::spawn_blocking(move || {
        let mut chunks = root
            .open_verified(workspace_id, object_ref, expected_object(&row.facts))
            .and_then(|verified| verified.decrypt(&identity))
            .map_err(|_| CliError::Object)?;
        let mut output = std::io::stdout().lock();
        while let Some(chunk) = chunks.next_chunk().map_err(|_| CliError::Object)? {
            output
                .write_all(&chunk.bytes)
                .map_err(|_| CliError::Output)?;
        }
        output.flush().map_err(|_| CliError::Output)
    })
    .await
    .map_err(|_| CliError::Object)?
}

/// A periodic token stays valid while the daily import renews it. A failure
/// is reported but does not stop an import that can still read the key.
async fn renew_token(config: &Config) {
    if let KeySource::OpenBao(store) = &config.key
        && let Err(error) = store.renew_token().await
    {
        eprintln!("attachments_token_renewal_failed {error}");
    }
}

async fn token_status(config: &Config) -> Result<String, CliError> {
    Ok(match &config.key {
        KeySource::IdentityFile(_) => "token-status: not_applicable\n".to_owned(),
        KeySource::OpenBao(store) => {
            let status = store.token_status().await.map_err(|_| CliError::Key)?;
            format!(
                "token-status: ttl_seconds={} renewable={}\n",
                status.ttl_seconds, status.renewable
            )
        }
    })
}

async fn execute(cli: Cli) -> Result<ExitCode, CliError> {
    let config = load_config(&cli.config)?;
    let print = |text: String| {
        std::io::stdout()
            .write_all(text.as_bytes())
            .map_err(|_| CliError::Output)
    };
    let checked = |passed: bool| {
        if passed {
            ExitCode::SUCCESS
        } else {
            ExitCode::from(3)
        }
    };
    Ok(match cli.command {
        Command::Import { source, only } => {
            let report = import(&config, &source, only.as_deref()).await?;
            print(report.lines())?;
            checked(report.passed())
        }
        Command::LinkUnresolved { list, apply } => {
            let report = link_unresolved(&config, &list, apply).await?;
            print(report.lines())?;
            checked(report.passed())
        }
        Command::Verify => {
            let report = verify(&config).await?;
            print(report.line())?;
            checked(report.passed())
        }
        Command::List => {
            list(&config, &mut std::io::stdout().lock()).await?;
            ExitCode::SUCCESS
        }
        Command::SkipIds => {
            skip_ids(&config, &mut std::io::stdout().lock()).await?;
            ExitCode::SUCCESS
        }
        Command::RefetchIds => {
            refetch_ids(&config, &mut std::io::stdout().lock()).await?;
            ExitCode::SUCCESS
        }
        Command::Extract { object_ref } => {
            extract(&config, object_ref, std::io::stdout().is_terminal()).await?;
            ExitCode::SUCCESS
        }
        Command::TokenStatus => {
            print(token_status(&config).await?)?;
            ExitCode::SUCCESS
        }
        Command::PruneAccessLog => {
            let removed = connect(&config)
                .await?
                .prune_file_access_log()
                .await
                .map_err(|_| CliError::Database)?;
            print(format!("prune-access-log: deleted={removed} result=pass\n"))?;
            ExitCode::SUCCESS
        }
    })
}

pub fn run(arguments: impl IntoIterator<Item = OsString>) -> ExitCode {
    let cli = match Cli::try_parse_from(arguments) {
        Ok(cli) => cli,
        Err(error) => {
            // clap prints help to stdout and usage errors to stderr. Usage
            // errors can echo arguments, so only their category is printed.
            if error.use_stderr() {
                eprintln!("attachments_usage_invalid");
                return ExitCode::from(2);
            }
            let _ = error.print();
            return ExitCode::SUCCESS;
        }
    };
    let Ok(runtime) = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    else {
        eprintln!("attachments_runtime_unavailable");
        return ExitCode::from(1);
    };
    match runtime.block_on(execute(cli)) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::from(error.exit_code())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn object_line(object_ref: &str, id: Option<&str>, origin: &str) -> String {
        serde_json::json!({
            "type": "object", "object_ref": object_ref, "slack_file_id": id, "origin": origin,
            "content_bytes": 1, "content_sha256": "a".repeat(64),
            "object_bytes": 201, "object_sha256": "b".repeat(64),
        })
        .to_string()
    }

    fn header(ok: usize, objects: usize, unavailable: usize) -> String {
        serde_json::json!({
            "schema": IMPORT_SCHEMA, "key_version": "k22-attach-v1",
            "ok_file_ids": ok, "objects": objects, "unavailable": unavailable,
        })
        .to_string()
    }

    fn parse(lines: &[String]) -> Result<(usize, usize), CliError> {
        let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
        parse_import_list(text.as_bytes(), "k22-attach-v1")
            .map(|list| (list.objects.len(), list.unavailable.len()))
    }

    #[test]
    fn the_import_list_is_checked_as_a_whole() {
        let first = Uuid::new_v4().to_string();
        let second = Uuid::new_v4().to_string();
        let third = Uuid::new_v4().to_string();
        let unavailable = |id: &str, reason: &str| {
            serde_json::json!({"type": "unavailable", "slack_file_id": id, "reason": reason})
                .to_string()
        };
        let valid = vec![
            header(1, 3, 1),
            object_line(&first, Some("F1"), "fetched"),
            object_line(&second, Some("F1"), "superseded"),
            object_line(&third, None, "manifest"),
            unavailable("F2", "too_large"),
        ];
        assert_eq!(parse(&valid), Ok((3, 1)));
        assert_eq!(
            parse(&[header(0, 1, 0), object_line(&first, None, "quarantine")]),
            Ok((1, 0))
        );
        let invalid = [
            // A truncated list: the header no longer matches.
            valid[..4].to_vec(),
            // Duplicate object, two current versions, or an ID on both sides.
            vec![
                header(2, 2, 0),
                object_line(&first, Some("F1"), "fetched"),
                object_line(&first, Some("F2"), "fetched"),
            ],
            vec![
                header(1, 2, 0),
                object_line(&first, Some("F1"), "fetched"),
                object_line(&second, Some("F1"), "fetched"),
            ],
            vec![
                header(1, 1, 1),
                object_line(&first, Some("F1"), "fetched"),
                unavailable("F1", "other"),
            ],
            // Names must match the origin, and values must be known.
            vec![header(0, 1, 0), object_line(&first, Some("F1"), "manifest")],
            vec![header(0, 1, 0), object_line(&first, None, "superseded")],
            vec![
                header(0, 1, 0),
                object_line(&first, Some("../F"), "quarantine"),
            ],
            vec![
                header(0, 1, 0),
                object_line(&first.to_uppercase(), Some("F1"), "quarantine"),
            ],
            vec![header(0, 0, 1), unavailable("F1", "network_error")],
            vec![header(0, 0, 0).replace("k22-attach-v1", "other-v1")],
            vec![header(0, 0, 0).replace('}', ",\"name\":\"x\"}")],
        ];
        for lines in invalid {
            assert_eq!(parse(&lines), Err(CliError::ImportList), "{lines:?}");
        }
        // The last line must be complete.
        let text = format!(
            "{}\n{}",
            header(1, 1, 0),
            object_line(&first, Some("F1"), "fetched")
        );
        assert!(parse_import_list(text.as_bytes(), "k22-attach-v1").is_err());
    }

    #[test]
    fn acceptance_requires_every_current_file_published_or_held() {
        let mut report = ImportReport {
            current_files: 3,
            ready: 2,
            held_not_ready: 1,
            ..ImportReport::default()
        };
        assert!(report.passed());
        report.held_not_ready = 0;
        assert!(!report.passed());
        report.held_unresolved = 1;
        assert!(report.passed());
        // A detached file is accounted for and reported, not a failure.
        report.held_unresolved = 0;
        report.detached = 1;
        assert!(report.passed());
        assert!(report.lines().contains(" detached=1 republished=0\n"));
        for failure in [
            |report: &mut ImportReport| report.failed = 1,
            |report: &mut ImportReport| report.not_listed = 1,
            |report: &mut ImportReport| report.detached = 0,
        ] {
            let mut failed = report;
            failure(&mut failed);
            assert!(!failed.passed());
            assert!(failed.lines().ends_with("result=fail\n"));
        }
    }

    #[test]
    fn key_versions_follow_the_ledger_constraint() {
        assert!(key_version_label("k22-attach-v1"));
        for invalid in ["", "K22", "-a", "a b"] {
            assert!(!key_version_label(invalid));
        }
    }
}
