//! Local encrypted attachment delivery for the D0 API.
//!
//! The database remains the authorization and locator boundary.  This module
//! only accepts the already-authorized `FileDeliveryRecord`; it does not accept
//! a path, URL, filename, or caller-selected object key.  The blocking age
//! decrypt is bounded by a small semaphore and the permit is moved into the
//! blocking closure so cancellation cannot release a slot while filesystem
//! work is still running.

use std::{sync::Arc, time::Duration};

use archive_adapters::FileDeliveryRecord;
use archive_objects::{D0_MAX_PLAINTEXT_BYTES, ObjectStore, ObjectStoreError};
use async_trait::async_trait;
use thiserror::Error;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use uuid::Uuid;

/// The D0 row labels accepted by the local provider.
pub const D0_CRYPTO_FORMAT: &str = "age-v1";
pub const D0_KEY_VERSION: &str = "d0-age-x25519-v1";
pub const MAX_FILE_CONTENT_BYTES: usize = D0_MAX_PLAINTEXT_BYTES;
/// Keep at most two blocking decrypts active.  The object store itself also
/// enforces ciphertext and plaintext byte limits.
pub const MAX_CONCURRENT_DECRYPTIONS: usize = 2;
/// Do not leave requests queued behind a saturated decrypt boundary forever;
/// the API maps a timeout here to the same static 503 as other provider
/// failures.
pub const MAX_DECRYPT_WAIT: Duration = Duration::from_millis(250);

/// Safe, static errors from the content boundary.  No filesystem path, age
/// error, key material, checksum, or object identifier is retained here.
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub enum ContentProviderError {
    #[error("invalid content metadata")]
    InvalidMetadata,
    #[error("content provider unavailable")]
    Unavailable,
}

/// Provider interface used by the API.  Authorization is deliberately not
/// part of this trait: callers must obtain a fresh record from `PgStore` both
/// before and immediately before returning bytes.
#[async_trait]
pub trait EncryptedObjectProvider: Send + Sync {
    async fn read_verified(
        &self,
        workspace_id: Uuid,
        record: &FileDeliveryRecord,
    ) -> Result<Vec<u8>, ContentProviderError>;
}

/// Local D0 provider backed by the bounded age object store.
///
/// `ObjectStore` intentionally does not implement `Debug`, so this wrapper
/// also does not implement `Debug`; private identities cannot accidentally be
/// formatted by a diagnostic path.
#[derive(Clone)]
pub struct LocalEncryptedObjectProvider {
    store: ObjectStore,
    decrypt_slots: Arc<Semaphore>,
}

impl LocalEncryptedObjectProvider {
    pub fn new(store: ObjectStore) -> Self {
        Self {
            store,
            decrypt_slots: Arc::new(Semaphore::new(MAX_CONCURRENT_DECRYPTIONS)),
        }
    }

    pub fn from_identity_file(
        root: impl AsRef<std::path::Path>,
        identity_file: impl AsRef<std::path::Path>,
    ) -> Result<Self, ObjectStoreError> {
        ObjectStore::from_identity_file(root, identity_file).map(Self::new)
    }

    #[cfg(test)]
    fn with_slots(store: ObjectStore, slots: Arc<Semaphore>) -> Self {
        Self {
            store,
            decrypt_slots: slots,
        }
    }
}

#[async_trait]
impl EncryptedObjectProvider for LocalEncryptedObjectProvider {
    async fn read_verified(
        &self,
        workspace_id: Uuid,
        record: &FileDeliveryRecord,
    ) -> Result<Vec<u8>, ContentProviderError> {
        let object_id = canonical_object_id(&record.object_ref)?;
        if record.metadata.state != "ready"
            || record.crypto_format != D0_CRYPTO_FORMAT
            || record.key_version != D0_KEY_VERSION
        {
            return Err(ContentProviderError::InvalidMetadata);
        }
        let expected_size = record
            .metadata
            .size
            .filter(|size| (0..=MAX_FILE_CONTENT_BYTES as i64).contains(size))
            .ok_or(ContentProviderError::InvalidMetadata)? as usize;
        let expected_checksum: [u8; 32] = record
            .checksum
            .as_slice()
            .try_into()
            .map_err(|_| ContentProviderError::InvalidMetadata)?;

        let permit =
            tokio::time::timeout(MAX_DECRYPT_WAIT, self.decrypt_slots.clone().acquire_owned())
                .await
                .map_err(|_| ContentProviderError::Unavailable)?
                .map_err(|_| ContentProviderError::Unavailable)?;
        let store = self.store.clone();
        let result = tokio::task::spawn_blocking(move || {
            // The permit lives until the blocking closure returns. Dropping
            // the request future cannot make a still-running decrypt invisible
            // to the concurrency bound.
            let _permit: OwnedSemaphorePermit = permit;
            store.get_verified(workspace_id, object_id, expected_checksum, expected_size)
        })
        .await
        .map_err(|_| ContentProviderError::Unavailable)?
        .map_err(map_object_error)?;
        Ok(result)
    }
}

fn canonical_object_id(raw: &str) -> Result<Uuid, ContentProviderError> {
    let parsed = Uuid::parse_str(raw).map_err(|_| ContentProviderError::InvalidMetadata)?;
    if parsed.to_string() != raw {
        return Err(ContentProviderError::InvalidMetadata);
    }
    Ok(parsed)
}

fn map_object_error(_error: ObjectStoreError) -> ContentProviderError {
    // Do not expose whether an object was missing, malformed, tampered with,
    // or unreadable. The API maps every provider failure to one safe 503.
    ContentProviderError::Unavailable
}

#[cfg(test)]
mod tests {
    use super::*;
    use archive_core::{FileDelivery, FileMetadata};
    use sha2::{Digest, Sha256};
    use std::{fs, os::unix::fs::PermissionsExt, path::PathBuf};
    use tokio::time::{Duration, sleep};

    fn record(object_ref: &str, checksum: Vec<u8>, size: Option<i64>) -> FileDeliveryRecord {
        // This provider reads only the locator, digest and size.
        FileDeliveryRecord {
            metadata: FileMetadata {
                id: Uuid::new_v4(),
                name: "synthetic.txt".to_owned(),
                mime_type: Some("text/plain".to_owned()),
                size,
                state: "ready".to_owned(),
                delivery: FileDelivery::Download,
                unavailable_reason: None,
            },
            object_ref: object_ref.to_owned(),
            checksum,
            crypto_format: D0_CRYPTO_FORMAT.to_owned(),
            key_version: D0_KEY_VERSION.to_owned(),
            content_bytes: size.unwrap_or_default().max(0) as u64,
            content_kind: "text".to_owned(),
            object_bytes: 1,
            object_sha256: vec![0; 32],
        }
    }

    fn temporary_root(label: &str) -> PathBuf {
        let root = std::env::temp_dir().canonicalize().unwrap().join(format!(
            "slacklogger-filecontent-{label}-{}",
            Uuid::new_v4()
        ));
        fs::create_dir_all(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        root
    }

    fn provider_with_object(
        plaintext: &[u8],
    ) -> (
        LocalEncryptedObjectProvider,
        Uuid,
        FileDeliveryRecord,
        PathBuf,
    ) {
        let root = temporary_root("object");
        let identity = age::x25519::Identity::generate();
        let object_root = root.join("objects");
        fs::create_dir(&object_root).unwrap();
        fs::set_permissions(&object_root, fs::Permissions::from_mode(0o700)).unwrap();
        let store = ObjectStore::from_identity(&object_root, identity).unwrap();
        let workspace_id = Uuid::new_v4();
        let object_id = Uuid::new_v4();
        let receipt = store.put(workspace_id, object_id, plaintext).unwrap();
        let record = record(
            &object_id.to_string(),
            receipt.plaintext_sha256.to_vec(),
            Some(plaintext.len() as i64),
        );
        (
            LocalEncryptedObjectProvider::new(store),
            workspace_id,
            record,
            root,
        )
    }

    #[tokio::test]
    async fn local_provider_returns_only_verified_plaintext() {
        let plaintext = b"synthetic attachment";
        let (provider, workspace_id, record, root) = provider_with_object(plaintext);
        let actual = provider.read_verified(workspace_id, &record).await.unwrap();
        assert_eq!(actual, plaintext);
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn metadata_mismatch_is_rejected_before_filesystem_access() {
        let (provider, workspace_id, mut record, root) = provider_with_object(b"synthetic");
        // A UUID without the canonical hyphens is either parsed as the same
        // UUID or rejected, and in both cases must not cross the locator
        // boundary as a valid canonical object reference.
        record.object_ref = record.object_ref.replace('-', "");
        assert_eq!(
            provider.read_verified(workspace_id, &record).await,
            Err(ContentProviderError::InvalidMetadata)
        );
        record.object_ref = Uuid::new_v4().to_string();
        record.crypto_format = "remote-url".to_owned();
        assert_eq!(
            provider.read_verified(workspace_id, &record).await,
            Err(ContentProviderError::InvalidMetadata)
        );
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn checksum_and_size_mismatch_never_return_bytes() {
        let (provider, workspace_id, mut record, root) = provider_with_object(b"synthetic");
        record.checksum = vec![0; 32];
        assert_eq!(
            provider.read_verified(workspace_id, &record).await,
            Err(ContentProviderError::Unavailable)
        );
        record.checksum = Sha256::digest(b"synthetic").to_vec();
        record.metadata.size = Some(3);
        assert_eq!(
            provider.read_verified(workspace_id, &record).await,
            Err(ContentProviderError::Unavailable)
        );
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn permits_are_bounded_while_a_blocking_read_runs() {
        // A missing object still exercises the blocking closure. Use one slot
        // to make the regression deterministic without exposing file bytes.
        let (provider, workspace_id, record, root) = provider_with_object(b"synthetic");
        let slots = Arc::new(Semaphore::new(1));
        let provider = LocalEncryptedObjectProvider::with_slots(provider.store, slots.clone());
        let held = slots.clone().acquire_owned().await.unwrap();
        let pending = tokio::spawn({
            let provider = provider.clone();
            let record = record.clone();
            async move { provider.read_verified(workspace_id, &record).await }
        });
        sleep(Duration::from_millis(20)).await;
        assert_eq!(slots.available_permits(), 0);
        drop(held);
        let _ = pending.await.unwrap();
        assert_eq!(slots.available_permits(), 1);
        let _ = fs::remove_dir_all(root);
    }
}
