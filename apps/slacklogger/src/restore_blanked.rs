//! Restore message bodies that a same-version content conflict blanked (the
//! store's behavior before deletion was disabled on 2026-11-09, operator
//! decision "元に戻してください … 基本的に削除はしない").
//!
//! Each blanked message is matched to the import pages that cover it by the
//! SHA-256 recorded in `import_page_reports`; the page file is found under
//! the given root by that hash alone (never by name), re-parsed with the
//! public import parser revision, and handed to the store, which writes only
//! when the record reproduces the stored identity, version and content hash.
//! Output is counts only: no path, name, ID or body is printed.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    str::FromStr,
    time::Duration,
};

use archive_adapters::{BlankedMessage, BlankedRestoreOutcome, PgStore};
use archive_core::{Change, SourceKind};
use archive_sources::{
    ImportMapping, ImportParser, ImportProvenance, PUBLIC_IMPORT_PARSER_REVISION,
};
use sha2::{Digest, Sha256};
use sqlx::{
    ConnectOptions,
    postgres::{PgConnectOptions, PgPoolOptions},
};

use crate::CliError;

/// Largest source page read.  Slack export day files are far smaller.
const MAX_SOURCE_BYTES: u64 = 64 * 1024 * 1024;
/// Upper bound on files visited under the root.
const MAX_VISITED_FILES: usize = 500_000;

#[derive(Debug, Default, Eq, PartialEq)]
struct Counts {
    candidates: usize,
    source_pages_wanted: usize,
    source_pages_found: usize,
    restored: usize,
    would_restore: usize,
    not_blanked: usize,
    source_mismatch: usize,
    no_source: usize,
}

pub(super) async fn run(export_root: &Path, apply: bool) -> Result<(), CliError> {
    let store = connect().await?;
    let blanked = store
        .list_blanked_messages()
        .await
        .map_err(CliError::Archive)?;
    let counts = restore_all(&store, &blanked, export_root, apply).await?;
    println!(
        "restore-blanked: apply={apply} candidates={} source_pages_wanted={} source_pages_found={} restored={} would_restore={} not_blanked={} source_mismatch={} no_source={}",
        counts.candidates,
        counts.source_pages_wanted,
        counts.source_pages_found,
        counts.restored,
        counts.would_restore,
        counts.not_blanked,
        counts.source_mismatch,
        counts.no_source,
    );
    if apply && counts.source_mismatch + counts.no_source > 0 {
        return Err(CliError::Runtime(
            "some blanked messages were not restored; see the counts",
        ));
    }
    Ok(())
}

async fn restore_all(
    store: &PgStore,
    blanked: &[BlankedMessage],
    export_root: &Path,
    apply: bool,
) -> Result<Counts, CliError> {
    let wanted = blanked
        .iter()
        .flat_map(|message| message.import_source_sha256.iter().cloned())
        .collect::<BTreeSet<_>>();
    let sources = index_sources(export_root, &wanted)?;
    let parser = ImportParser::new(PUBLIC_IMPORT_PARSER_REVISION).map_err(CliError::Parse)?;
    let observed_at = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
    let mut counts = Counts {
        candidates: blanked.len(),
        source_pages_wanted: wanted.len(),
        source_pages_found: sources.len(),
        ..Counts::default()
    };
    for message in blanked {
        let mut outcome = None;
        for sha in &message.import_source_sha256 {
            let Some(path) = sources.get(sha) else {
                continue;
            };
            let bytes = fs::read(path).map_err(|_| CliError::Filesystem)?;
            if hex_sha256(&bytes) != *sha {
                // Changed since it was indexed: never trust it.
                continue;
            }
            let mapping = ImportMapping::new(
                message.workspace_id,
                message.channel_id,
                message.source_team_id.clone(),
                message.source_channel_id.clone(),
                vec![message.source_channel_id.clone()],
            )
            .map_err(CliError::Parse)?;
            let provenance =
                ImportProvenance::new("restore-blanked-messages", &observed_at, SourceKind::Import)
                    .map_err(CliError::Parse)?;
            let batch = parser
                .parse(&bytes, &mapping, SourceKind::Import, provenance)
                .map_err(CliError::Parse)?;
            for event in batch.events.iter().filter(|event| {
                event.source.ts == message.source_ts
                    && matches!(event.change, Change::Upsert { .. })
            }) {
                let result = store
                    .restore_blanked_message(message.message_id, event, apply)
                    .await
                    .map_err(CliError::Archive)?;
                outcome = Some(result);
                if result != BlankedRestoreOutcome::SourceMismatch {
                    break;
                }
            }
            if outcome.is_some_and(|result| result != BlankedRestoreOutcome::SourceMismatch) {
                break;
            }
        }
        match outcome {
            Some(BlankedRestoreOutcome::Restored) => counts.restored += 1,
            Some(BlankedRestoreOutcome::WouldRestore) => counts.would_restore += 1,
            Some(BlankedRestoreOutcome::NotBlanked) => counts.not_blanked += 1,
            Some(BlankedRestoreOutcome::SourceMismatch) => counts.source_mismatch += 1,
            None => counts.no_source += 1,
        }
    }
    Ok(counts)
}

/// Map each wanted SHA-256 to one regular `.json` file under `root` with
/// exactly that content.  Symlinks are not followed.
fn index_sources(
    root: &Path,
    wanted: &BTreeSet<String>,
) -> Result<BTreeMap<String, PathBuf>, CliError> {
    let mut found = BTreeMap::new();
    if wanted.is_empty() {
        return Ok(found);
    }
    let root_meta = fs::symlink_metadata(root).map_err(|_| CliError::Filesystem)?;
    if !root_meta.is_dir() {
        return Err(CliError::Usage("--export-root must be a directory"));
    }
    let mut stack = vec![root.to_path_buf()];
    let mut visited = 0_usize;
    while let Some(dir) = stack.pop() {
        let entries = fs::read_dir(&dir).map_err(|_| CliError::Filesystem)?;
        for entry in entries {
            let entry = entry.map_err(|_| CliError::Filesystem)?;
            let path = entry.path();
            let meta = fs::symlink_metadata(&path).map_err(|_| CliError::Filesystem)?;
            if meta.is_dir() {
                stack.push(path);
                continue;
            }
            if !meta.is_file()
                || meta.len() > MAX_SOURCE_BYTES
                || path.extension().and_then(|ext| ext.to_str()) != Some("json")
            {
                continue;
            }
            visited += 1;
            if visited > MAX_VISITED_FILES {
                return Err(CliError::Usage("--export-root has too many files"));
            }
            let bytes = fs::read(&path).map_err(|_| CliError::Filesystem)?;
            let sha = hex_sha256(&bytes);
            if wanted.contains(&sha) {
                found.entry(sha).or_insert(path);
                if found.len() == wanted.len() {
                    return Ok(found);
                }
            }
        }
    }
    Ok(found)
}

fn hex_sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

async fn connect() -> Result<PgStore, CliError> {
    let options = PgConnectOptions::from_str(&crate::required_env("DATABASE_URL")?)
        .map_err(|_| CliError::Database)?
        .disable_statement_logging();
    if std::env::var("SLACKLOGGER_MODE").ok().as_deref()
        == Some(crate::public_collector_runtime::MODE)
    {
        // The collector's fixed production database and application role.
        crate::public_collector_runtime::validate_database_options(&options)?;
    } else {
        // Otherwise only an approved D0 cluster (tests).
        crate::validate_database_options(&options, crate::DatabaseRole::Application)?;
    }
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .acquire_timeout(Duration::from_secs(10))
        .connect_with(options)
        .await
        .map_err(|_| CliError::Database)?;
    crate::build_store(pool, crate::cursor_signing_key()?, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_finds_files_only_by_content_hash() {
        let root =
            std::env::temp_dir().join(format!("restore-blanked-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(root.join("a/b")).unwrap();
        fs::write(root.join("a/b/2026-09-18.json"), b"[1]").unwrap();
        fs::write(root.join("a/other.json"), b"[2]").unwrap();
        fs::write(root.join("a/b/notes.txt"), b"[1]").unwrap();
        let wanted = [hex_sha256(b"[1]"), hex_sha256(b"[3]")]
            .into_iter()
            .collect::<BTreeSet<_>>();
        let found = index_sources(&root, &wanted).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(
            found.get(&hex_sha256(b"[1]")),
            Some(&root.join("a/b/2026-09-18.json"))
        );
        assert!(index_sources(&root, &BTreeSet::new()).unwrap().is_empty());
        assert!(index_sources(&root.join("a/other.json"), &wanted).is_err());
        fs::remove_dir_all(&root).unwrap();
    }
}
