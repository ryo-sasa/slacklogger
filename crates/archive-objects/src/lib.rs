//! Bounded, local encrypted-object storage for attachments.
//!
//! Objects use the standard binary age format and X25519 recipients. This
//! crate deliberately does not expose passphrase, SSH, plugin, remote-store,
//! or arbitrary-path features. It is a filesystem boundary only; database
//! rows and API authorization are owned by later layers.
//!
//! `ObjectRoot` holds no key: it encrypts for a service and a recovery
//! recipient and verifies ciphertext and plaintext while streaming.
//! `ObjectStore` is the single-identity D0 fixture store on the same layout.

use std::{
    fs::{self, File},
    io::Read,
    path::{Component, Path, PathBuf},
    str::FromStr,
};

use age::x25519;
use sha2::{Digest, Sha256};
use uuid::Uuid;

mod kind;
mod root;

pub use kind::{ContentKind, KindDetector};
pub use root::{
    ExpectedObject, Installed, ObjectRoot, PlaintextChunk, PlaintextChunks, RecipientPair,
    STREAM_CHUNK_BYTES, SealedObject, VerifiedCiphertext, inspect_ciphertext, parse_recipient,
};

/// Maximum plaintext size for the D0 development object boundary.
pub const D0_MAX_PLAINTEXT_BYTES: usize = 1_048_576;

/// Maximum ciphertext size accepted by the D0 development object boundary.
///
/// The extra headroom covers standard age framing while retaining a strict
/// bounded allocation for reads. This is a storage limit, not a promise that
/// larger production objects are supported.
pub const D0_MAX_CIPHERTEXT_BYTES: usize = 2 * 1_048_576;

/// Default plaintext limit for stored attachments.
pub const DEFAULT_MAX_PLAINTEXT_BYTES: u64 = 2 << 30;
/// No configuration can raise the plaintext limit above this.
pub const HARD_MAX_PLAINTEXT_BYTES: u64 = 4 << 30;

const MAX_IDENTITY_FILE_BYTES: usize = 4_096;

/// The only supported private-key type for this crate.
pub type X25519Identity = x25519::Identity;

/// The trusted metadata returned after a successful object publication.
///
/// The checksum is over the plaintext and is intended to be persisted in the
/// database alongside the file locator. Consumers serving an object should
/// call get_verified() with these database values.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ObjectReceipt {
    pub workspace_id: Uuid,
    pub object_id: Uuid,
    pub plaintext_bytes: usize,
    pub ciphertext_bytes: usize,
    pub plaintext_sha256: [u8; 32],
    pub ciphertext_sha256: [u8; 32],
    pub content_kind: ContentKind,
}

/// Bounded object sizes selected by the caller within the hard limits.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ObjectLimits {
    pub max_plaintext_bytes: u64,
    pub max_ciphertext_bytes: u64,
}

impl ObjectLimits {
    /// The synthetic D0 limits: 1 MiB plaintext and 2 MiB ciphertext.
    pub const fn d0() -> Self {
        Self {
            max_plaintext_bytes: D0_MAX_PLAINTEXT_BYTES as u64,
            max_ciphertext_bytes: D0_MAX_CIPHERTEXT_BYTES as u64,
        }
    }

    /// Limits for a configured plaintext size, with room for the age header
    /// and the 16-byte tag of every 64 KiB chunk.
    pub const fn for_plaintext(max_plaintext_bytes: u64) -> Self {
        Self {
            max_plaintext_bytes,
            max_ciphertext_bytes: max_plaintext_bytes
                .saturating_add(max_plaintext_bytes / 2048)
                .saturating_add(64 * 1024),
        }
    }

    fn validate(self) -> Result<Self, ObjectStoreError> {
        let ceiling = Self::for_plaintext(HARD_MAX_PLAINTEXT_BYTES);
        if self.max_plaintext_bytes > HARD_MAX_PLAINTEXT_BYTES
            || self.max_ciphertext_bytes > ceiling.max_ciphertext_bytes
            || self.max_plaintext_bytes == 0
            || self.max_ciphertext_bytes == 0
        {
            return Err(ObjectStoreError::InvalidLimits);
        }
        Ok(self)
    }
}

impl Default for ObjectLimits {
    fn default() -> Self {
        Self::for_plaintext(DEFAULT_MAX_PLAINTEXT_BYTES)
    }
}

/// Errors intentionally contain no filesystem path, key material, age body,
/// or other dynamic detail. Callers can use code() for safe metrics.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ObjectStoreError {
    InvalidRootPath,
    InvalidRootDirectory,
    InvalidRootPermissions,
    InvalidIdentityPath,
    InvalidIdentityFile,
    InvalidIdentityPermissions,
    InvalidIdentity,
    SymlinkRejected,
    InvalidLimits,
    PlaintextTooLarge,
    CiphertextTooLarge,
    ObjectNotFound,
    ObjectAlreadyExists,
    EncryptionFailed,
    DecryptionFailed,
    PlaintextMetadataMismatch,
    ObjectMetadataMismatch,
    RecipientMismatch,
    AtomicPublishFailed,
    Filesystem,
    Cancelled,
}

impl ObjectStoreError {
    pub const fn code(self) -> &'static str {
        match self {
            Self::InvalidRootPath => "invalid_object_root_path",
            Self::InvalidRootDirectory => "invalid_object_root_directory",
            Self::InvalidRootPermissions => "invalid_object_root_permissions",
            Self::InvalidIdentityPath => "invalid_object_identity_path",
            Self::InvalidIdentityFile => "invalid_object_identity_file",
            Self::InvalidIdentityPermissions => "invalid_object_identity_permissions",
            Self::InvalidIdentity => "invalid_object_identity",
            Self::SymlinkRejected => "object_symlink_rejected",
            Self::InvalidLimits => "invalid_object_limits",
            Self::PlaintextTooLarge => "object_plaintext_too_large",
            Self::CiphertextTooLarge => "object_ciphertext_too_large",
            Self::ObjectNotFound => "object_not_found",
            Self::ObjectAlreadyExists => "object_already_exists",
            Self::EncryptionFailed => "object_encryption_failed",
            Self::DecryptionFailed => "object_decryption_failed",
            Self::PlaintextMetadataMismatch => "object_plaintext_metadata_mismatch",
            Self::ObjectMetadataMismatch => "object_ciphertext_metadata_mismatch",
            Self::RecipientMismatch => "object_recipient_mismatch",
            Self::AtomicPublishFailed => "object_atomic_publish_failed",
            Self::Filesystem => "object_filesystem_error",
            Self::Cancelled => "object_read_cancelled",
        }
    }
}

impl std::fmt::Display for ObjectStoreError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.code())
    }
}

impl std::error::Error for ObjectStoreError {}

/// Filesystem-backed D0 store with one in-memory identity.
///
/// The identity is held in memory after a caller explicitly loads it. This
/// type intentionally has no Debug implementation so private key material
/// cannot be accidentally formatted by an application log.
#[derive(Clone)]
pub struct ObjectStore {
    root: ObjectRoot,
    identity: X25519Identity,
}

impl ObjectStore {
    /// Open an existing object root (0700, or setgid 2750) with an in-memory
    /// X25519 key and the D0 limits.
    pub fn from_identity(
        root: impl AsRef<Path>,
        identity: X25519Identity,
    ) -> Result<Self, ObjectStoreError> {
        Self::from_identity_with_limits(root, identity, ObjectLimits::d0())
    }

    /// Open an existing object root (0700, or setgid 2750) with bounded custom
    /// limits.
    pub fn from_identity_with_limits(
        root: impl AsRef<Path>,
        identity: X25519Identity,
        limits: ObjectLimits,
    ) -> Result<Self, ObjectStoreError> {
        Ok(Self {
            root: ObjectRoot::open(root, limits)?,
            identity,
        })
    }

    /// Load an X25519 identity from an absolute, non-symlink 0600 file.
    ///
    /// The identity file is expected to be outside the repository. Its
    /// contents are never included in an error, Debug, or log value.
    pub fn from_identity_file(
        root: impl AsRef<Path>,
        identity_file: impl AsRef<Path>,
    ) -> Result<Self, ObjectStoreError> {
        let identity = load_identity(identity_file.as_ref())?;
        Self::from_identity(root, identity)
    }

    /// Return the deterministic object path derived only from two UUIDs.
    pub fn object_path(&self, workspace_id: Uuid, object_id: Uuid) -> PathBuf {
        self.root.object_path(workspace_id, object_id)
    }

    /// Encrypt to this store's own recipient and atomically publish one object
    /// without replacing an object.
    pub fn put(
        &self,
        workspace_id: Uuid,
        object_id: Uuid,
        plaintext: &[u8],
    ) -> Result<ObjectReceipt, ObjectStoreError> {
        if plaintext.len() as u64 > self.root.limits().max_plaintext_bytes {
            return Err(ObjectStoreError::PlaintextTooLarge);
        }
        let recipient = self.identity.to_public();
        let sealed = self.root.seal_to(
            workspace_id,
            object_id,
            std::iter::once(&recipient as &dyn age::Recipient),
            &mut &plaintext[..],
        )?;
        Ok(ObjectReceipt {
            workspace_id,
            object_id,
            plaintext_bytes: plaintext.len(),
            ciphertext_bytes: sealed.object_bytes as usize,
            plaintext_sha256: sealed.content_sha256,
            ciphertext_sha256: sealed.object_sha256,
            content_kind: sealed.content_kind,
        })
    }

    /// Verify a stored object and report the same facts as `put`.
    pub fn verified_receipt(
        &self,
        workspace_id: Uuid,
        object_id: Uuid,
        expected_plaintext_sha256: [u8; 32],
        expected_plaintext_bytes: usize,
    ) -> Result<ObjectReceipt, ObjectStoreError> {
        let (ciphertext, plaintext) = self.decrypt(workspace_id, object_id)?;
        let plaintext_sha256 = sha256(&plaintext);
        if plaintext.len() != expected_plaintext_bytes
            || plaintext_sha256 != expected_plaintext_sha256
        {
            return Err(ObjectStoreError::PlaintextMetadataMismatch);
        }
        let mut kind = KindDetector::new();
        kind.update(&plaintext);
        Ok(ObjectReceipt {
            workspace_id,
            object_id,
            plaintext_bytes: plaintext.len(),
            ciphertext_bytes: ciphertext.len(),
            plaintext_sha256,
            ciphertext_sha256: sha256(&ciphertext),
            content_kind: kind.finish(),
        })
    }

    /// Fully authenticate and decrypt one bounded object. Returns the
    /// ciphertext that was read and its plaintext.
    fn decrypt(
        &self,
        workspace_id: Uuid,
        object_id: Uuid,
    ) -> Result<(Vec<u8>, Vec<u8>), ObjectStoreError> {
        let limits = self.root.limits();
        let file = self.root.open_object(workspace_id, object_id)?;
        let length = file
            .metadata()
            .map_err(|_| ObjectStoreError::Filesystem)?
            .len();
        if length > limits.max_ciphertext_bytes {
            return Err(ObjectStoreError::CiphertextTooLarge);
        }
        let mut ciphertext = Vec::with_capacity(length as usize);
        file.take(limits.max_ciphertext_bytes + 1)
            .read_to_end(&mut ciphertext)
            .map_err(|_| ObjectStoreError::Filesystem)?;
        if ciphertext.len() as u64 > limits.max_ciphertext_bytes {
            return Err(ObjectStoreError::CiphertextTooLarge);
        }
        // age::decrypt returns only after the authenticated file stream has
        // been verified. Do not expose any bytes from a failed decryption.
        let plaintext = age::decrypt(&self.identity, &ciphertext)
            .map_err(|_| ObjectStoreError::DecryptionFailed)?;
        if plaintext.len() as u64 > limits.max_plaintext_bytes {
            return Err(ObjectStoreError::PlaintextTooLarge);
        }
        Ok((ciphertext, plaintext))
    }

    /// Decrypt an object and require the trusted database checksum and size.
    ///
    /// A valid age ciphertext can be produced by any holder of the public
    /// recipient. The database checksum therefore binds the returned bytes to
    /// the metadata row that authorized this object. The checksum and size
    /// are checked only after age authentication has completed, and no bytes
    /// from a failed check are returned.
    pub fn get(
        &self,
        workspace_id: Uuid,
        object_id: Uuid,
        expected_plaintext_sha256: [u8; 32],
        expected_plaintext_bytes: usize,
    ) -> Result<Vec<u8>, ObjectStoreError> {
        self.get_verified(
            workspace_id,
            object_id,
            expected_plaintext_sha256,
            expected_plaintext_bytes,
        )
    }

    /// Named alias for get() used by callers that want to make the metadata
    /// verification visible at an attachment-serving call site.
    pub fn get_verified(
        &self,
        workspace_id: Uuid,
        object_id: Uuid,
        expected_plaintext_sha256: [u8; 32],
        expected_plaintext_bytes: usize,
    ) -> Result<Vec<u8>, ObjectStoreError> {
        let (_, plaintext) = self.decrypt(workspace_id, object_id)?;
        let actual_plaintext_sha256 = sha256(&plaintext);
        if plaintext.len() != expected_plaintext_bytes
            || actual_plaintext_sha256 != expected_plaintext_sha256
        {
            return Err(ObjectStoreError::PlaintextMetadataMismatch);
        }
        Ok(plaintext)
    }

    /// Remove one object of a D0 fixture. Missing objects are an idempotent
    /// Ok(false). The attachment importer and delivery never delete objects.
    pub fn delete(&self, workspace_id: Uuid, object_id: Uuid) -> Result<bool, ObjectStoreError> {
        let path = self.root.object_path(workspace_id, object_id);
        let shard = path.parent().ok_or(ObjectStoreError::Filesystem)?;
        let workspace_dir = shard.parent().ok_or(ObjectStoreError::Filesystem)?;
        for directory in [workspace_dir, shard] {
            match fs::symlink_metadata(directory) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
                Err(_) => return Err(ObjectStoreError::Filesystem),
                Ok(metadata) if metadata.file_type().is_symlink() => {
                    return Err(ObjectStoreError::SymlinkRejected);
                }
                Ok(metadata) if !metadata.is_dir() => return Err(ObjectStoreError::Filesystem),
                Ok(_) => {}
            }
        }
        match fs::symlink_metadata(&path) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() {
                    return Err(ObjectStoreError::SymlinkRejected);
                }
                if !metadata.is_file() {
                    return Err(ObjectStoreError::Filesystem);
                }
                fs::remove_file(&path).map_err(|_| ObjectStoreError::Filesystem)?;
                File::open(shard)
                    .and_then(|directory| directory.sync_all())
                    .map_err(|_| ObjectStoreError::Filesystem)?;
                Ok(true)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(_) => Err(ObjectStoreError::Filesystem),
        }
    }
}

fn validate_root(path: &Path) -> Result<(PathBuf, root::RootLayout), ObjectStoreError> {
    validate_absolute_existing(path, ObjectStoreError::InvalidRootPath)?;
    let metadata =
        fs::symlink_metadata(path).map_err(|_| ObjectStoreError::InvalidRootDirectory)?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(ObjectStoreError::InvalidRootDirectory);
    }
    let layout =
        root::RootLayout::of_root(&metadata).ok_or(ObjectStoreError::InvalidRootPermissions)?;
    Ok((path.to_owned(), layout))
}

fn sha256(value: &[u8]) -> [u8; 32] {
    let digest = Sha256::digest(value);
    let mut output = [0_u8; 32];
    output.copy_from_slice(&digest);
    output
}

fn load_identity(path: &Path) -> Result<X25519Identity, ObjectStoreError> {
    validate_absolute_existing(path, ObjectStoreError::InvalidIdentityPath)?;
    let metadata = fs::symlink_metadata(path).map_err(|_| ObjectStoreError::InvalidIdentityFile)?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(ObjectStoreError::InvalidIdentityFile);
    }
    if !private_mode(&metadata, 0o600) {
        return Err(ObjectStoreError::InvalidIdentityPermissions);
    }
    let parent = path.parent().ok_or(ObjectStoreError::InvalidIdentityPath)?;
    let parent_metadata =
        fs::symlink_metadata(parent).map_err(|_| ObjectStoreError::InvalidIdentityPermissions)?;
    if parent_metadata.file_type().is_symlink()
        || !parent_metadata.is_dir()
        || !private_mode(&parent_metadata, 0o700)
    {
        return Err(ObjectStoreError::InvalidIdentityPermissions);
    }
    if metadata.len() > MAX_IDENTITY_FILE_BYTES as u64 {
        return Err(ObjectStoreError::InvalidIdentityFile);
    }
    // Do not trust the earlier metadata length: a replacement or append can
    // happen after stat(). Read only one byte beyond the hard bound and reject
    // that result without allocating an unbounded buffer.
    let identity_file = File::open(path).map_err(|_| ObjectStoreError::InvalidIdentityFile)?;
    let mut raw = Vec::with_capacity(metadata.len() as usize);
    identity_file
        .take(MAX_IDENTITY_FILE_BYTES as u64 + 1)
        .read_to_end(&mut raw)
        .map_err(|_| ObjectStoreError::InvalidIdentityFile)?;
    if raw.len() > MAX_IDENTITY_FILE_BYTES {
        return Err(ObjectStoreError::InvalidIdentityFile);
    }
    let value = std::str::from_utf8(&raw).map_err(|_| ObjectStoreError::InvalidIdentity)?;
    parse_identity(value)
}

/// Parse the text of one age identity: exactly one key line, with optional
/// comment and blank lines. Nothing from the input is echoed in errors.
pub fn parse_identity(value: &str) -> Result<X25519Identity, ObjectStoreError> {
    if value.len() > MAX_IDENTITY_FILE_BYTES {
        return Err(ObjectStoreError::InvalidIdentity);
    }
    let mut identity_line = None;
    for line in value.lines() {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.is_empty() {
            continue;
        }
        if line.trim_start().starts_with('#') {
            continue;
        }
        // The key line itself is strict: no leading/trailing or embedded
        // whitespace. This rejects multiple identities and plugin records.
        if line != line.trim() || line.chars().any(char::is_whitespace) {
            return Err(ObjectStoreError::InvalidIdentity);
        }
        if identity_line.replace(line).is_some() {
            return Err(ObjectStoreError::InvalidIdentity);
        }
    }
    let identity_line = identity_line.ok_or(ObjectStoreError::InvalidIdentity)?;
    X25519Identity::from_str(identity_line).map_err(|_| ObjectStoreError::InvalidIdentity)
}

fn validate_absolute_existing(
    path: &Path,
    error: ObjectStoreError,
) -> Result<(), ObjectStoreError> {
    if !path.is_absolute() {
        return Err(error);
    }
    let mut current = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => current.push(component.as_os_str()),
            Component::CurDir | Component::ParentDir => return Err(error),
            Component::Normal(value) => {
                current.push(value);
                let metadata = fs::symlink_metadata(&current).map_err(|_| error)?;
                if metadata.file_type().is_symlink() {
                    return Err(ObjectStoreError::SymlinkRejected);
                }
            }
        }
    }
    Ok(())
}

fn reject_symlink(path: &Path) -> Result<(), ObjectStoreError> {
    let metadata = fs::symlink_metadata(path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            ObjectStoreError::ObjectNotFound
        } else {
            ObjectStoreError::Filesystem
        }
    })?;
    if metadata.file_type().is_symlink() {
        Err(ObjectStoreError::SymlinkRejected)
    } else {
        Ok(())
    }
}

#[cfg(unix)]
fn private_mode(metadata: &fs::Metadata, expected: u32) -> bool {
    use std::os::unix::fs::PermissionsExt;

    metadata.permissions().mode() & 0o777 == expected
}

#[cfg(not(unix))]
fn private_mode(_metadata: &fs::Metadata, _expected: u32) -> bool {
    // The D0 contract depends on POSIX mode bits. Do not claim that a
    // Windows/native non-Unix filesystem has equivalent private permissions.
    false
}

fn set_mode(path: &Path, mode: u32) -> Result<(), ObjectStoreError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        fs::set_permissions(path, fs::Permissions::from_mode(mode))
            .map_err(|_| ObjectStoreError::Filesystem)?;
    }
    let _ = (path, mode);
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{
        fs::{self, OpenOptions},
        io::Write,
        process::{Command, Stdio},
        time::{SystemTime, UNIX_EPOCH},
    };

    #[cfg(unix)]
    use age::secrecy::ExposeSecret;
    #[cfg(unix)]
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt, symlink};

    struct TestRoot(PathBuf);

    impl TestRoot {
        fn new() -> Self {
            let suffix = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("test clock")
                .as_nanos();
            let path = std::env::temp_dir()
                .canonicalize()
                .expect("canonical test temporary directory")
                .join(format!("slacklogger-objects-{suffix}-{}", Uuid::new_v4()));
            fs::create_dir(&path).expect("test root");
            #[cfg(unix)]
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).expect("test root mode");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn make_store(root: &TestRoot, identity: &X25519Identity) -> ObjectStore {
        ObjectStore::from_identity(root.path(), identity.clone()).expect("test store")
    }

    fn ids() -> (Uuid, Uuid) {
        (
            Uuid::from_u128(0x11111111111141118111111111111111),
            Uuid::from_u128(0x22222222222242228222222222222222),
        )
    }

    #[test]
    fn correct_key_round_trip_and_duplicate_write_is_rejected() {
        let root = TestRoot::new();
        let identity = X25519Identity::generate();
        let store = make_store(&root, &identity);
        let (workspace, object) = ids();
        let receipt = store
            .put(workspace, object, b"synthetic attachment")
            .expect("put");
        assert_eq!(receipt.workspace_id, workspace);
        assert_eq!(receipt.object_id, object);
        assert_eq!(receipt.plaintext_bytes, b"synthetic attachment".len());
        assert_eq!(
            receipt.ciphertext_bytes,
            fs::metadata(store.object_path(workspace, object))
                .expect("ciphertext metadata")
                .len() as usize
        );
        let expected_sha256 = sha256(b"synthetic attachment");
        assert_eq!(receipt.plaintext_sha256, expected_sha256);
        assert_eq!(
            store
                .get(
                    workspace,
                    object,
                    expected_sha256,
                    b"synthetic attachment".len()
                )
                .expect("verified get"),
            b"synthetic attachment"
        );
        assert_eq!(
            store.put(workspace, object, b"replacement"),
            Err(ObjectStoreError::ObjectAlreadyExists)
        );
    }

    #[test]
    fn wrong_key_is_rejected_without_plaintext() {
        let root = TestRoot::new();
        let identity = X25519Identity::generate();
        let store = make_store(&root, &identity);
        let (workspace, object) = ids();
        store
            .put(workspace, object, b"synthetic secret")
            .expect("put");
        let wrong = make_store(&root, &X25519Identity::generate());
        assert_eq!(
            wrong.get(
                workspace,
                object,
                sha256(b"synthetic secret"),
                b"synthetic secret".len(),
            ),
            Err(ObjectStoreError::DecryptionFailed)
        );
    }

    #[test]
    fn verified_get_rejects_a_valid_reencrypted_blob_with_wrong_metadata() {
        let root = TestRoot::new();
        let identity = X25519Identity::generate();
        let store = make_store(&root, &identity);
        let (workspace, object) = ids();
        let receipt = store
            .put(workspace, object, b"database-bound bytes")
            .expect("put");
        let replacement = age::encrypt(&identity.to_public(), b"different valid bytes")
            .expect("replacement encryption");
        fs::write(store.object_path(workspace, object), replacement).expect("replacement write");
        assert_eq!(
            store
                .get(
                    workspace,
                    object,
                    sha256(b"different valid bytes"),
                    b"different valid bytes".len(),
                )
                .expect("valid age get"),
            b"different valid bytes"
        );
        assert_eq!(
            store.get_verified(
                workspace,
                object,
                receipt.plaintext_sha256,
                receipt.plaintext_bytes,
            ),
            Err(ObjectStoreError::PlaintextMetadataMismatch)
        );
    }

    #[test]
    fn tamper_and_truncate_are_rejected() {
        let root = TestRoot::new();
        let identity = X25519Identity::generate();
        let store = make_store(&root, &identity);
        let (workspace, object) = ids();
        store
            .put(workspace, object, b"synthetic secret")
            .expect("put");
        let path = store.object_path(workspace, object);
        let mut ciphertext = fs::read(&path).expect("ciphertext");
        *ciphertext.last_mut().expect("age bytes") ^= 1;
        fs::write(&path, ciphertext).expect("tamper");
        assert_eq!(
            store.get(
                workspace,
                object,
                sha256(b"synthetic secret"),
                b"synthetic secret".len(),
            ),
            Err(ObjectStoreError::DecryptionFailed)
        );

        store.delete(workspace, object).expect("delete");
        store
            .put(workspace, object, b"synthetic secret")
            .expect("put again");
        let metadata = fs::metadata(&path).expect("metadata");
        let file = OpenOptions::new()
            .write(true)
            .open(&path)
            .expect("truncate file");
        file.set_len(metadata.len() - 1).expect("truncate");
        assert_eq!(
            store.get(
                workspace,
                object,
                sha256(b"synthetic secret"),
                b"synthetic secret".len(),
            ),
            Err(ObjectStoreError::DecryptionFailed)
        );
    }

    #[test]
    fn limits_are_enforced_before_publish_and_on_read() {
        let root = TestRoot::new();
        let identity = X25519Identity::generate();
        let store = ObjectStore::from_identity_with_limits(
            root.path(),
            identity,
            ObjectLimits {
                max_plaintext_bytes: 3,
                max_ciphertext_bytes: 1_024,
            },
        )
        .expect("limited store");
        let (workspace, object) = ids();
        assert_eq!(
            store.put(workspace, object, b"four"),
            Err(ObjectStoreError::PlaintextTooLarge)
        );
        store.put(workspace, object, b"ok").expect("small put");
        let path = store.object_path(workspace, object);
        let mut file = OpenOptions::new().append(true).open(path).expect("append");
        file.write_all(&[0_u8; 1_025]).expect("oversize");
        assert_eq!(
            store.get(workspace, object, [0; 32], 2),
            Err(ObjectStoreError::CiphertextTooLarge)
        );
    }

    #[test]
    fn delete_is_idempotent() {
        let root = TestRoot::new();
        let identity = X25519Identity::generate();
        let store = make_store(&root, &identity);
        let (workspace, object) = ids();
        assert!(!store.delete(workspace, object).expect("missing delete"));
        store.put(workspace, object, b"synthetic").expect("put");
        assert!(store.delete(workspace, object).expect("delete"));
        assert!(!store.delete(workspace, object).expect("repeat delete"));
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_and_non_absolute_identity_paths_are_rejected() {
        let root = TestRoot::new();
        let outside = TestRoot::new();
        let identity = X25519Identity::generate();
        let (workspace, object) = ids();
        let outside_file = outside.path().join("outside");
        fs::write(&outside_file, b"outside").expect("outside file");
        let workspace_path = root.path().join(workspace.to_string());
        symlink(outside.path(), &workspace_path).expect("workspace symlink");
        let store = make_store(&root, &identity);
        assert_eq!(
            store.put(workspace, object, b"blocked"),
            Err(ObjectStoreError::SymlinkRejected)
        );

        fs::remove_file(&workspace_path).expect("remove symlink");
        store.put(workspace, object, b"synthetic").expect("put");
        let object_path = store.object_path(workspace, object);
        store.delete(workspace, object).expect("delete");
        symlink(&outside_file, &object_path).expect("object symlink");
        assert_eq!(
            store.get(workspace, object, [0; 32], 0),
            Err(ObjectStoreError::SymlinkRejected)
        );
        assert_eq!(
            store.delete(workspace, object),
            Err(ObjectStoreError::SymlinkRejected)
        );

        assert!(matches!(
            ObjectStore::from_identity_file(root.path(), Path::new("relative.key")),
            Err(ObjectStoreError::InvalidIdentityPath)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn identity_file_requires_absolute_0600_and_round_trips() {
        let root = TestRoot::new();
        let identity = X25519Identity::generate();
        let identity_path = root.path().join("identity");
        let serialized = identity.to_string();
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&identity_path)
            .expect("identity file");
        file.write_all(b"# created: synthetic test\r\n")
            .expect("identity comment");
        file.write_all(b"\r\n").expect("identity blank line");
        file.write_all(serialized.expose_secret().as_bytes())
            .expect("identity bytes");
        file.write_all(b"\r\n").expect("identity newline");
        file.sync_all().expect("identity sync");
        let store =
            ObjectStore::from_identity_file(root.path(), &identity_path).expect("load identity");
        let (workspace, object) = ids();
        store.put(workspace, object, b"identity file").expect("put");
        assert_eq!(
            store
                .get(
                    workspace,
                    object,
                    sha256(b"identity file"),
                    b"identity file".len(),
                )
                .expect("get"),
            b"identity file"
        );
    }

    #[ignore = "requires the age CLI in PATH; run explicitly in the root WSL environment"]
    #[test]
    fn age_cli_round_trip_interoperability() {
        let root = TestRoot::new();
        let identity = X25519Identity::generate();
        let identity_path = root.path().join("interop.identity");
        let serialized = identity.to_string();
        let recipient = identity.to_public().to_string();
        let mut identity_file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&identity_path)
            .expect("interop identity file");
        identity_file
            .write_all(b"# created: synthetic interop test\n")
            .expect("interop comment");
        identity_file
            .write_all(b"# public key: ")
            .expect("interop public comment");
        identity_file
            .write_all(recipient.as_bytes())
            .expect("interop public value");
        identity_file
            .write_all(b"\n\n")
            .expect("interop blank line");
        identity_file
            .write_all(serialized.expose_secret().as_bytes())
            .expect("interop private value");
        identity_file.write_all(b"\n").expect("interop newline");
        identity_file.sync_all().expect("interop identity sync");

        let store = ObjectStore::from_identity_file(root.path(), &identity_path)
            .expect("load interop identity");
        let (workspace, object) = ids();
        let store_plaintext = b"synthetic object-store to age-cli";
        let receipt = store
            .put(workspace, object, store_plaintext)
            .expect("store interop object");
        let cli_decrypted = root.path().join("cli-decrypted");
        let status = Command::new("age")
            .arg("-d")
            .arg("-i")
            .arg(&identity_path)
            .arg("-o")
            .arg(&cli_decrypted)
            .arg(store.object_path(workspace, object))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("age CLI decrypt");
        assert!(status.success(), "age CLI decrypt failed");
        assert!(
            fs::read(&cli_decrypted).expect("CLI plaintext").as_slice() == store_plaintext,
            "age CLI decrypt mismatch"
        );

        let cli_plaintext = b"synthetic age-cli to object-store";
        let cli_plaintext_path = root.path().join("cli-plaintext");
        let cli_ciphertext_path = root.path().join("cli-ciphertext.age");
        fs::write(&cli_plaintext_path, cli_plaintext).expect("CLI input");
        let status = Command::new("age")
            .arg("-r")
            .arg(&recipient)
            .arg("-o")
            .arg(&cli_ciphertext_path)
            .arg(&cli_plaintext_path)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("age CLI encrypt");
        assert!(status.success(), "age CLI encrypt failed");

        store
            .delete(workspace, object)
            .expect("remove store object");
        fs::rename(&cli_ciphertext_path, store.object_path(workspace, object))
            .expect("install CLI ciphertext");
        assert!(
            store
                .get_verified(
                    workspace,
                    object,
                    sha256(cli_plaintext),
                    cli_plaintext.len()
                )
                .expect("store decrypt CLI ciphertext")
                .as_slice()
                == cli_plaintext,
            "object-store decrypt mismatch"
        );
        assert_eq!(receipt.plaintext_bytes, store_plaintext.len());
    }
}
