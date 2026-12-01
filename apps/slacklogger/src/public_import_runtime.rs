//! Explicit offline-only public import. A command runs ONE original-file unit;
//! waves are metadata references, never a loop/parallel execution instruction.
//! No Slack credentials, HTTP client, autojoin or viewer membership authority.
use super::*;
use archive_adapters::{
    LedgerBatchSummary, LedgerManifestUnitRun, PinnedPublicCollectionPlan, PublicImportBatchPlan,
    PublicLedgerImportManifest, PublicLedgerManifestPin,
};
use archive_sources::{OfflineImportOptions, PUBLIC_IMPORT_PARSER_REVISION};
use serde::Deserialize;
use std::{
    collections::BTreeSet,
    ffi::CString,
    os::fd::{AsRawFd, FromRawFd},
    time::Duration,
};

pub(super) const MODE: &str = "production-public-import";
const METADATA_LIMIT: usize = 2 * 1024 * 1024;
const SOURCE_LIMIT: usize = 16 * 1024 * 1024;
const FROZEN_TARGET_COUNT: usize = 140;

/// All paths are explicit private files. Pins come from a separately approved
/// scope/bundle, not a hash computed and trusted automatically by this command.
#[derive(Debug, clap::Args)]
pub(super) struct ContextArgs {
    #[arg(long)]
    pub plan: PathBuf,
    #[arg(long)]
    pub plan_sha256: String,
    #[arg(long)]
    pub wave: PathBuf,
    #[arg(long)]
    pub wave_sha256: String,
    #[arg(long)]
    pub reference_index: u32,
    #[arg(long)]
    pub manifest: PathBuf,
    #[arg(long)]
    pub manifest_sha256: String,
    #[arg(long)]
    pub pin: PathBuf,
    #[arg(long)]
    pub pin_sha256: String,
    #[arg(long)]
    pub locators: PathBuf,
    #[arg(long)]
    pub locators_sha256: String,
    #[arg(long)]
    pub roots: PathBuf,
    #[arg(long)]
    pub roots_sha256: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Roots {
    revision: String,
    roots: Vec<PathBuf>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Locators {
    revision: String,
    entries: Vec<Locator>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Locator {
    unit_index: i64,
    source_sha256: String,
    path: PathBuf,
}
struct Context {
    collection: PinnedPublicCollectionPlan,
    manifest: PublicLedgerImportManifest,
    pin: PublicLedgerManifestPin,
    locators: Locators,
}
fn rejected() -> CliError {
    CliError::Config("public native import admission rejected")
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
fn canonical_outside_checkout(path: &Path) -> bool {
    let Some(repo) = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
    else {
        return false;
    };
    let canonical: PathBuf = path.components().collect();
    path.is_absolute()
        && !path.starts_with(repo)
        && path != Path::new("/")
        && path
            .components()
            .skip(1)
            .all(|c| matches!(c, Component::Normal(_)))
        && canonical.as_os_str() == path.as_os_str()
}

/// Same strict FD-relative discipline as the legacy production loader. Kept
/// here because that loader is private to the parent-owned legacy module.
/// Private metadata MUST be single-link; unchanged read-only archive originals
/// may have stable hardlinks (verified SHA/ordinal, no rewriting/rechunking).
fn read_file(path: &Path, limit: usize, private: bool) -> Result<Vec<u8>, CliError> {
    if !canonical_outside_checkout(path) || limit == 0 {
        return Err(rejected());
    }
    let components: Vec<_> = path.components().collect();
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
        // SAFETY: owned directory FD and NUL-terminated single component.
        let fd = unsafe { libc::openat(directory.as_raw_fd(), name.as_ptr(), flags) };
        if fd < 0 {
            return Err(rejected());
        }
        // SAFETY: openat returned a new uniquely owned FD.
        let file = unsafe { File::from_raw_fd(fd) };
        if final_component {
            let before = file.metadata().map_err(|_| rejected())?;
            let parent = directory.metadata().map_err(|_| rejected())?;
            if !before.is_file()
                || before.nlink() < 1
                || before.len() > limit as u64
                || (private
                    && (before.nlink() != 1
                        || before.mode() & 0o7777 != 0o600
                        || before.uid() != unsafe { libc::geteuid() }
                        || parent.mode() & 0o7777 != 0o700
                        || parent.uid() != unsafe { libc::geteuid() }))
            {
                return Err(rejected());
            }
            let mut bytes = Vec::new();
            (&file)
                .take(limit as u64 + 1)
                .read_to_end(&mut bytes)
                .map_err(|_| rejected())?;
            let after = file.metadata().map_err(|_| rejected())?;
            if bytes.len() > limit
                || bytes.len() as u64 != before.len()
                || before.dev() != after.dev()
                || before.ino() != after.ino()
                || before.len() != after.len()
                || before.mode() != after.mode()
                || before.uid() != after.uid()
                || before.mtime() != after.mtime()
                || before.mtime_nsec() != after.mtime_nsec()
                || before.ctime() != after.ctime()
                || before.ctime_nsec() != after.ctime_nsec()
                || before.nlink() != after.nlink()
            {
                return Err(rejected());
            }
            return Ok(bytes);
        }
        directory = file;
    }
    Err(rejected())
}
fn read_pinned(path: &Path, pin: &str) -> Result<Vec<u8>, CliError> {
    if !sha_ok(pin) {
        return Err(rejected());
    }
    let bytes = read_file(path, METADATA_LIMIT, true)?;
    if hash(&bytes) != pin {
        return Err(rejected());
    }
    Ok(bytes)
}
fn validate_roots(roots: &Roots) -> Result<(), CliError> {
    if roots.revision != "public-native-original-roots-v1"
        || roots.roots.is_empty()
        || roots.roots.len() > 128
    {
        return Err(rejected());
    }
    for (i, root) in roots.roots.iter().enumerate() {
        if !canonical_outside_checkout(root)
            || root.components().count() < 3
            || roots
                .roots
                .iter()
                .enumerate()
                .any(|(j, other)| i != j && (root.starts_with(other) || other.starts_with(root)))
        {
            return Err(rejected());
        }
    }
    Ok(())
}
fn validate_locators(
    locators: &Locators,
    roots: &Roots,
    manifest: &PublicLedgerImportManifest,
) -> Result<(), CliError> {
    validate_roots(roots)?;
    if locators.revision != "ledger-native-locators-v1"
        || locators.entries.len() != manifest.units().len()
    {
        return Err(rejected());
    }
    let mut seen = BTreeSet::new();
    let mut paths = BTreeSet::new();
    for locator in &locators.entries {
        let unit = manifest
            .units()
            .iter()
            .find(|u| u.unit_index == locator.unit_index)
            .ok_or_else(rejected)?;
        if !seen.insert(locator.unit_index)
            || !paths.insert(&locator.path)
            || locator.source_sha256 != unit.original_source_sha256
            || !canonical_outside_checkout(&locator.path)
            || !roots
                .roots
                .iter()
                .any(|root| locator.path.starts_with(root) && locator.path != *root)
        {
            return Err(rejected());
        }
    }
    Ok(())
}
fn load_context(args: &ContextArgs) -> Result<Context, CliError> {
    load_context_for_mode(args, env::var("SLACKLOGGER_MODE").ok().as_deref())
}
fn load_context_for_mode(args: &ContextArgs, mode: Option<&str>) -> Result<Context, CliError> {
    if mode != Some(MODE) {
        return Err(rejected());
    }
    let collection = PinnedPublicCollectionPlan::parse_pinned(
        &read_pinned(&args.plan, &args.plan_sha256)?,
        &args.plan_sha256,
    )
    .map_err(|_| rejected())?;
    // Stage a subset by wave/reference, NOT by modifying/expanding this plan.
    if collection.plan().targets.len() != FROZEN_TARGET_COUNT
        || collection.plan().slack_team_id != slacklogger::production_admission::TEAM
    {
        return Err(rejected());
    }
    let wave = PublicImportBatchPlan::parse_pinned(
        &read_pinned(&args.wave, &args.wave_sha256)?,
        &args.wave_sha256,
        &collection,
    )
    .map_err(|_| rejected())?;
    wave.validate_input_pins(
        args.reference_index,
        &args.manifest_sha256,
        &args.pin_sha256,
        &args.locators_sha256,
    )
    .map_err(|_| rejected())?;
    let pin: PublicLedgerManifestPin =
        serde_json::from_slice(&read_pinned(&args.pin, &args.pin_sha256)?)
            .map_err(|_| rejected())?;
    if pin.manifest_file_sha256 != args.manifest_sha256 {
        return Err(rejected());
    }
    let manifest = PublicLedgerImportManifest::parse_pinned(
        &read_pinned(&args.manifest, &args.manifest_sha256)?,
        &pin,
        &collection,
    )
    .map_err(|_| rejected())?;
    wave.validate_manifest(args.reference_index, &manifest, &collection)
        .map_err(|_| rejected())?;
    let locators: Locators =
        serde_json::from_slice(&read_pinned(&args.locators, &args.locators_sha256)?)
            .map_err(|_| rejected())?;
    let roots: Roots = serde_json::from_slice(&read_pinned(&args.roots, &args.roots_sha256)?)
        .map_err(|_| rejected())?;
    validate_locators(&locators, &roots, &manifest)?;
    Ok(Context {
        collection,
        manifest,
        pin,
        locators,
    })
}

fn validate_database_options(options: &PgConnectOptions) -> Result<(), CliError> {
    use slacklogger::production_admission as fixed;
    if options.get_socket().is_some()
        || options.get_host() != fixed::HOST
        || options.get_port() != fixed::DATABASE_PORT
        || options.get_database() != Some(fixed::DATABASE)
        || options.get_username() != APP_ROLE
    {
        return Err(rejected());
    }
    Ok(())
}
async fn connect_context(context: &Context) -> Result<PgStore, CliError> {
    // No collector auto-connect, migration URL, Slack auth or embedding provider.
    let options = PgConnectOptions::from_str(&required_env("DATABASE_URL")?)
        .map_err(|_| rejected())?
        .disable_statement_logging();
    validate_database_options(&options)?;
    let pool = PgPoolOptions::new()
        .max_connections(3)
        .acquire_timeout(Duration::from_secs(5))
        .connect_with(options)
        .await
        .map_err(|_| CliError::Database)?;
    if !archive_adapters::public_worker_admission::public_worker_role_is_allowed(
        &pool,
        archive_adapters::public_worker_admission::PublicWorkerKind::Import,
    )
    .await
    .map_err(|_| CliError::Database)?
    {
        return Err(rejected());
    }
    let allowed: bool = sqlx::query_scalar(
        "SELECT current_database()=$1 AND current_user::text=$2
           AND NOT pg_has_role(current_user,'slacklogger_owner','MEMBER')
           AND NOT EXISTS(SELECT 1 FROM pg_roles r
             WHERE (r.rolsuper OR r.rolbypassrls OR r.rolcreaterole OR r.rolcreatedb)
               AND pg_has_role(current_user,r.rolname,'MEMBER'))
           AND NOT has_table_privilege(current_user,'public.public_collection_target_admissions','INSERT')
           AND NOT has_table_privilege(current_user,'public.public_collection_target_admissions','DELETE')
           AND NOT has_table_privilege(current_user,'public.public_collection_target_admissions','TRUNCATE')
           AND NOT EXISTS(SELECT 1 FROM pg_attribute a
             WHERE a.attrelid='public.public_collection_target_admissions'::regclass
                AND a.attnum>0 AND NOT a.attisdropped
                AND (has_column_privilege(current_user,a.attrelid,a.attname,'INSERT')
                  OR (a.attname<>'lock_guard'
                    AND has_column_privilege(current_user,a.attrelid,a.attname,'UPDATE'))))")
        .bind(slacklogger::production_admission::DATABASE).bind(APP_ROLE)
        .fetch_one(&pool).await.map_err(|_| CliError::Database)?;
    let identity: Uuid = sqlx::query_scalar(
        "SELECT identity_id FROM public.ingestion_ledger_database_identity WHERE singleton",
    )
    .fetch_one(&pool)
    .await
    .map_err(|_| CliError::Database)?;
    let plan = context.collection.plan();
    if !allowed
        || identity != plan.database_identity
        || hash(
            &serde_json::to_vec(&("slacklogger.ledger.database.v1", identity))
                .map_err(|_| rejected())?,
        ) != plan.db_logical_hash
    {
        return Err(rejected());
    }
    // Pin at the DB authority boundary too; count or channel names are no proof.
    let target = context.manifest.target();
    let bound: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM public.public_collection_target_admissions
         WHERE workspace_id=$1 AND channel_id=$2 AND slack_team_id=$3 AND slack_channel_id=$4
           AND mapping_evidence_hash=$5 AND collection_plan_sha256=$6 AND channel_kind='public')",
    )
    .bind(target.workspace_id)
    .bind(target.channel_id)
    .bind(&target.slack_team_id)
    .bind(&target.slack_channel_id)
    .bind(&target.mapping_evidence_hash)
    .bind(context.collection.sha256())
    .fetch_one(&pool)
    .await
    .map_err(|_| CliError::Database)?;
    if !bound {
        return Err(rejected());
    }
    PgStore::new(pool, cursor_signing_key()?).map_err(|_| rejected())
}
fn print_summary(label: &str, summary: &LedgerBatchSummary) -> Result<(), CliError> {
    // Typed counts/status only: no originals, paths, bodies, SQL or DB URLs.
    println!(
        "{label}: {}",
        serde_json::to_string(summary).map_err(|_| rejected())?
    );
    if !summary.complete {
        return Err(CliError::Runtime(
            "ledger is partial/pending; retain DB accounting and reconcile before retry",
        ));
    }
    Ok(())
}
async fn validate_live_preflight(store: &PgStore, context: &Context) -> Result<(), CliError> {
    let target = context.manifest.target();
    let allowed: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM public.workspaces w
         JOIN public.channels c ON c.workspace_id=w.id AND c.id=$2
         JOIN public.collection_targets ct ON ct.workspace_id=w.id AND ct.channel_id=c.id
         JOIN public.public_collection_target_admissions a ON a.workspace_id=w.id AND a.channel_id=c.id
         WHERE w.id=$1 AND w.slack_team_id=$3 AND w.state='enabled'
           AND c.slack_channel_id=$4 AND c.kind='public' AND a.channel_kind='public' AND NOT c.archived AND c.collected
           AND ct.enabled AND ct.approved_scope='messages' AND ct.checked_at IS NOT NULL
           AND ct.checked_at<=clock_timestamp()
           AND a.slack_team_id=$3 AND a.slack_channel_id=$4 AND a.mapping_evidence_hash=$5
           AND a.collection_plan_sha256=$6 AND a.ordinary_public AND a.collector_member
           AND a.checked_at<=clock_timestamp() AND a.fresh_until>clock_timestamp())")
        .bind(target.workspace_id).bind(target.channel_id).bind(&target.slack_team_id)
        .bind(&target.slack_channel_id).bind(&target.mapping_evidence_hash).bind(context.collection.sha256())
        .fetch_one(store.pool()).await.map_err(|_| CliError::Database)?;
    if !allowed {
        return Err(rejected());
    }
    Ok(())
}
pub(super) async fn ledger_status_public(args: &ContextArgs) -> Result<(), CliError> {
    let context = load_context(args)?; // Private metadata only. Never opens an original.
    let store = connect_context(&context).await?;
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM ingestion_ledger_batches WHERE batch_id=$1)",
    )
    .bind(context.manifest.batch().batch_id)
    .fetch_one(store.pool())
    .await
    .map_err(|_| CliError::Database)?;
    let summary = if exists {
        // Avoid materializing unbounded retry history through the legacy
        // projection API. The operator must review an excessive batch offline.
        let bounded: bool = sqlx::query_scalar(
            "SELECT count(*)<=1024 FROM ingestion_ledger_attempts WHERE batch_id=$1",
        )
        .bind(context.manifest.batch().batch_id)
        .fetch_one(store.pool())
        .await
        .map_err(|_| CliError::Database)?;
        if !bounded {
            return Err(CliError::Runtime(
                "batch retry history exceeds bounded status limit; explicit review required",
            ));
        }
        let projection = store
            .ledger_projection(context.manifest.batch().batch_id)
            .await
            .map_err(|_| CliError::Database)?;
        if projection.batch != *context.manifest.batch()
            || projection
                .units
                .iter()
                .any(|u| !context.manifest.units().contains(u))
        {
            return Err(rejected());
        }
        projection
            .latest_receipt_summary()
            .map_err(|_| rejected())?
    } else {
        LedgerBatchSummary {
            unregistered: context.manifest.batch().observation_count as u64,
            unprocessed_units: context.manifest.batch().unit_count as u64,
            ..LedgerBatchSummary::default()
        }
    };
    print_summary("ledger-status-public", &summary)
}

pub(super) async fn ledger_import_public(
    args: &ContextArgs,
    unit_index: i64,
    attempt_id: Uuid,
    observed_at: &str,
) -> Result<(), CliError> {
    if unit_index < 1 || attempt_id.is_nil() {
        return Err(rejected());
    }
    let context = load_context(args)?;
    let unit = context
        .manifest
        .units()
        .iter()
        .find(|u| u.unit_index == unit_index)
        .ok_or_else(rejected)?;
    let locator = context
        .locators
        .entries
        .iter()
        .find(|l| l.unit_index == unit_index)
        .ok_or_else(rejected)?;
    let provenance = ImportProvenance::new("public-pinned-ledger", observed_at, SourceKind::Import)
        .map_err(|_| rejected())?;
    let parser = ImportParser::new(PUBLIC_IMPORT_PARSER_REVISION).map_err(|_| rejected())?;
    let store = connect_context(&context).await?;
    // Reject current ineligibility before opening an original. This is NOT the
    // commit authority: the ledger repeats it under locks in the receipt tx.
    validate_live_preflight(&store, &context).await?;
    // One public offline unit per workspace at a time. Competing explicit runs
    // fail rather than fanning out an entire wave; collection is independent.
    // The guard is transaction-scoped, so error/interrupt drops release it.
    let mut guard = store.pool().begin().await.map_err(|_| CliError::Database)?;
    let key = i32::from_be_bytes(
        context.manifest.target().workspace_id.as_bytes()[..4]
            .try_into()
            .map_err(|_| rejected())?,
    );
    let acquired: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(1818584931,$1)")
        .bind(key)
        .fetch_one(&mut *guard)
        .await
        .map_err(|_| CliError::Database)?;
    if !acquired {
        return Err(CliError::Runtime(
            "another bounded public import unit is active",
        ));
    }
    let bytes = read_file(&locator.path, SOURCE_LIMIT, false)?;
    if hash(&bytes) != unit.original_source_sha256 {
        return Err(rejected());
    }
    let (_, receipt) = context.manifest.run_unit(&context.pin, &context.collection, store.clone(),
        LedgerManifestUnitRun { unit_index, attempt_id, bytes: &bytes, parser: &parser, provenance,
            options: OfflineImportOptions::default() }).await.map_err(|_| {
                CliError::Runtime("public ledger unit failed; inspect status and reconcile the SAME attempt before retry")
            })?;
    guard.commit().await.map_err(|_| {
        CliError::Runtime("unit receipt may be committed; inspect DB status before retry")
    })?;
    println!(
        "ledger-import-public: committed=true unit_complete={} records={} units_run=1",
        receipt.complete,
        receipt.records.len()
    );
    if !receipt.complete {
        return Err(CliError::Runtime(
            "public unit receipt is partial; retained for explicit review",
        ));
    }
    Ok(())
}

/// Old CLI still connects through strict production-k22 single-principal
/// readiness. Only accounting changes: partial attachments/unknown/planned/newer
/// failed attempts cannot be hidden behind historical successful receipts.
pub(super) async fn legacy_ledger_status(
    batch_id: Uuid,
    initial_k22: bool,
) -> Result<(), CliError> {
    if !production_runtime::active() || batch_id.is_nil() {
        return Err(rejected());
    }
    let store = connect_store_with_provider(None).await?;
    let projection = store
        .ledger_projection(batch_id)
        .await
        .map_err(|_| CliError::Database)?;
    production_runtime::validate_target(
        slacklogger::production_admission::TEAM,
        projection.batch.workspace_id,
        projection.batch.channel_id,
    )?;
    if projection.batch.database_target_sha256
        != store
            .ledger_database_target_sha256()
            .await
            .map_err(|_| CliError::Database)?
        || (initial_k22
            && (projection.batch.unit_count != 96 || projection.batch.observation_count != 1777))
    {
        return Err(rejected());
    }
    let summary = projection
        .latest_receipt_summary()
        .map_err(|_| rejected())?;
    // Retain the legacy key/value output prefix while fixing its completion
    // source. New counters explain attachment-only partial and zero-row units.
    println!(
        "ledger-status: complete={} observations={} success={} duplicate_skip={} held={} failed={} planned={} unprocessed={} unregistered={} scanned_through={} db_receipted_through={} receipted_partial_units={} failed_units={} planned_units={}",
        summary.complete,
        summary.observations,
        summary.success,
        summary.duplicate_skip,
        summary.held,
        summary.failed,
        summary.planned,
        summary.unprocessed,
        summary.unregistered,
        projection.scanned_through,
        projection.db_receipted_through,
        summary.receipted_partial_units,
        summary.failed_units,
        summary.planned_units
    );
    if !summary.complete {
        return Err(CliError::Runtime(
            "k22 ledger is not complete; DB accounting retained",
        ));
    }
    Ok(())
}

#[cfg(test)]
#[path = "public_import_runtime_tests.rs"]
mod tests;
