//! Key-free object root: streamed encryption for two recipients, verified
//! installation, bounded verified reads and chunked verified decryption.
//!
//! Every path is derived from two UUIDs. Objects are published by hard-linking
//! a fully synced temporary file, so an existing object is never replaced.

use std::{
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

use age::x25519;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{ContentKind, KindDetector, ObjectLimits, ObjectStoreError};

/// Plaintext chunk size used for streaming (the age payload chunk size).
pub const STREAM_CHUNK_BYTES: usize = 64 * 1024;
const MAX_HEADER_BYTES: usize = 16 * 1024;
const TEMP_ATTEMPTS: usize = 8;
const SHARED_DIRECTORY_MODE: u32 = 0o2750;
const SHARED_OBJECT_MODE: u32 = 0o640;

/// The two recipients every stored object is encrypted to: the service key
/// that the Web uses and the recovery key kept off this machine.
#[derive(Clone)]
pub struct RecipientPair {
    service: x25519::Recipient,
    recovery: x25519::Recipient,
}

impl RecipientPair {
    pub fn new(
        service: x25519::Recipient,
        recovery: x25519::Recipient,
    ) -> Result<Self, ObjectStoreError> {
        if service.to_string() == recovery.to_string() {
            return Err(ObjectStoreError::RecipientMismatch);
        }
        Ok(Self { service, recovery })
    }
}

/// Parse one `age1...` public key line.
pub fn parse_recipient(value: &str) -> Result<x25519::Recipient, ObjectStoreError> {
    value
        .trim()
        .parse::<x25519::Recipient>()
        .map_err(|_| ObjectStoreError::RecipientMismatch)
}

/// Facts about one encrypted object, measured while writing or decrypting it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SealedObject {
    pub content_bytes: u64,
    pub content_sha256: [u8; 32],
    pub content_kind: ContentKind,
    pub object_bytes: u64,
    pub object_sha256: [u8; 32],
}

/// Trusted database values an object must match before any byte is released.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ExpectedObject {
    pub content_bytes: u64,
    pub content_sha256: [u8; 32],
    pub object_bytes: u64,
    pub object_sha256: [u8; 32],
}

impl SealedObject {
    pub fn expected(&self) -> ExpectedObject {
        ExpectedObject {
            content_bytes: self.content_bytes,
            content_sha256: self.content_sha256,
            object_bytes: self.object_bytes,
            object_sha256: self.object_sha256,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Installed {
    New,
    AlreadyPresent,
}

/// Who may read the objects, taken from the root directory when it is opened.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RootLayout {
    /// A 0700 root: directories are 0700 and objects 0600.
    Private,
    /// A setgid 2750 root whose group reads the objects. Every directory is
    /// 2750 and every stored object 0640, with the owner and group of the root.
    Shared { owner: u32, group: u32 },
}

impl RootLayout {
    /// `None` for a root with any other permissions. A group-readable root
    /// without setgid is refused: new entries would not take its group.
    pub(crate) fn of_root(metadata: &fs::Metadata) -> Option<Self> {
        if crate::private_mode(metadata, 0o700) {
            return Some(Self::Private);
        }
        let (mode, owner, group) = mode_and_ownership(metadata)?;
        (mode == SHARED_DIRECTORY_MODE).then_some(Self::Shared { owner, group })
    }

    fn directory_mode(self) -> u32 {
        match self {
            Self::Private => 0o700,
            Self::Shared { .. } => SHARED_DIRECTORY_MODE,
        }
    }

    fn accepts_directory(self, metadata: &fs::Metadata) -> bool {
        match self {
            Self::Private => crate::private_mode(metadata, 0o700),
            Self::Shared { owner, group } => {
                mode_and_ownership(metadata) == Some((SHARED_DIRECTORY_MODE, owner, group))
            }
        }
    }

    /// Whether a stored object keeps what its readers need. A private root has
    /// no such rule: only its owner reads it.
    fn accepts_object(self, metadata: &fs::Metadata) -> bool {
        match self {
            Self::Private => true,
            Self::Shared { owner, group } => {
                mode_and_ownership(metadata) == Some((SHARED_OBJECT_MODE, owner, group))
            }
        }
    }

    /// Give a completely written temporary file its stored permissions and
    /// check them, before it gets an object name. The file stays owner-only
    /// while it is written.
    fn finish_object(self, file: &File) -> Result<(), ObjectStoreError> {
        if self == Self::Private {
            return Ok(());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            file.set_permissions(fs::Permissions::from_mode(SHARED_OBJECT_MODE))
                .map_err(|_| ObjectStoreError::Filesystem)?;
        }
        let metadata = file.metadata().map_err(|_| ObjectStoreError::Filesystem)?;
        if self.accepts_object(&metadata) {
            Ok(())
        } else {
            Err(ObjectStoreError::InvalidRootPermissions)
        }
    }
}

/// The permission and special bits, the owner and the group.
#[cfg(unix)]
fn mode_and_ownership(metadata: &fs::Metadata) -> Option<(u32, u32, u32)> {
    use std::os::unix::fs::MetadataExt;

    Some((metadata.mode() & 0o7777, metadata.uid(), metadata.gid()))
}

#[cfg(not(unix))]
fn mode_and_ownership(_metadata: &fs::Metadata) -> Option<(u32, u32, u32)> {
    None
}

/// A directory holding `<workspace>/<2 hex>/<object>.age`, either private to
/// its owner or readable by its group. See `RootLayout`.
#[derive(Clone)]
pub struct ObjectRoot {
    root: PathBuf,
    layout: RootLayout,
    limits: ObjectLimits,
}

impl ObjectRoot {
    pub fn open(root: impl AsRef<Path>, limits: ObjectLimits) -> Result<Self, ObjectStoreError> {
        let (root, layout) = crate::validate_root(root.as_ref())?;
        Ok(Self {
            root,
            layout,
            limits: limits.validate()?,
        })
    }

    pub fn limits(&self) -> ObjectLimits {
        self.limits
    }

    /// The deterministic path of one object. No caller-supplied component is
    /// accepted. The two-character level keeps directory listings small.
    pub fn object_path(&self, workspace_id: Uuid, object_id: Uuid) -> PathBuf {
        let name = object_id.to_string();
        self.root
            .join(workspace_id.to_string())
            .join(&name[..2])
            .join(format!("{name}.age"))
    }

    /// Check every directory of an object path without creating anything.
    fn existing_path(
        &self,
        workspace_id: Uuid,
        object_id: Uuid,
    ) -> Result<PathBuf, ObjectStoreError> {
        let path = self.object_path(workspace_id, object_id);
        let shard = path.parent().ok_or(ObjectStoreError::Filesystem)?;
        let workspace = shard.parent().ok_or(ObjectStoreError::Filesystem)?;
        for directory in [workspace, shard] {
            crate::reject_symlink(directory)?;
        }
        Ok(path)
    }

    fn ensure_shard_dir(
        &self,
        workspace_id: Uuid,
        object_id: Uuid,
    ) -> Result<PathBuf, ObjectStoreError> {
        let path = self.object_path(workspace_id, object_id);
        let shard = path.parent().ok_or(ObjectStoreError::Filesystem)?;
        let workspace = shard.parent().ok_or(ObjectStoreError::Filesystem)?;
        ensure_object_dir(self.layout, workspace, &self.root)?;
        ensure_object_dir(self.layout, shard, workspace)?;
        Ok(shard.to_owned())
    }

    /// Open an object file after refusing symlinks and special files.
    pub(crate) fn open_object(
        &self,
        workspace_id: Uuid,
        object_id: Uuid,
    ) -> Result<File, ObjectStoreError> {
        open_regular(&self.existing_path(workspace_id, object_id)?)
    }

    /// Encrypt `source` for both recipients while hashing both sides, then
    /// publish without replacing an existing object. Memory use does not grow
    /// with the object size. A source larger than the limit publishes nothing.
    pub fn seal(
        &self,
        workspace_id: Uuid,
        object_id: Uuid,
        recipients: &RecipientPair,
        source: &mut dyn Read,
    ) -> Result<SealedObject, ObjectStoreError> {
        let list: [&dyn age::Recipient; 2] = [&recipients.service, &recipients.recovery];
        self.seal_to(workspace_id, object_id, list.into_iter(), source)
    }

    pub(crate) fn seal_to<'a>(
        &self,
        workspace_id: Uuid,
        object_id: Uuid,
        recipients: impl Iterator<Item = &'a dyn age::Recipient>,
        source: &mut dyn Read,
    ) -> Result<SealedObject, ObjectStoreError> {
        let encryptor = age::Encryptor::with_recipients(recipients)
            .map_err(|_| ObjectStoreError::EncryptionFailed)?;
        self.publish(workspace_id, object_id, |temporary| {
            let output = HashingWriter::new(temporary, self.limits.max_ciphertext_bytes);
            let mut writer = encryptor
                .wrap_output(output)
                .map_err(|_| ObjectStoreError::EncryptionFailed)?;
            let mut buffer = vec![0_u8; STREAM_CHUNK_BYTES];
            let mut hash = Sha256::new();
            let mut kind = KindDetector::new();
            let mut total = 0_u64;
            loop {
                let read = source
                    .read(&mut buffer)
                    .map_err(|_| ObjectStoreError::Filesystem)?;
                if read == 0 {
                    break;
                }
                total += read as u64;
                if total > self.limits.max_plaintext_bytes {
                    return Err(ObjectStoreError::PlaintextTooLarge);
                }
                hash.update(&buffer[..read]);
                kind.update(&buffer[..read]);
                writer
                    .write_all(&buffer[..read])
                    .map_err(|_| ObjectStoreError::EncryptionFailed)?;
            }
            let output = writer
                .finish()
                .map_err(|_| ObjectStoreError::EncryptionFailed)?;
            let (object_bytes, object_sha256) = output.finish();
            Ok(SealedObject {
                content_bytes: total,
                content_sha256: finalize(hash),
                content_kind: kind.finish(),
                object_bytes,
                object_sha256,
            })
        })
    }

    /// Copy an already verified ciphertext into place. The copied bytes must
    /// have the expected size and SHA-256. Installing the same object again is
    /// reported as `AlreadyPresent`; different bytes under the same name fail.
    pub fn install(
        &self,
        workspace_id: Uuid,
        object_id: Uuid,
        source: &Path,
        object_bytes: u64,
        object_sha256: [u8; 32],
    ) -> Result<Installed, ObjectStoreError> {
        if object_bytes > self.limits.max_ciphertext_bytes {
            return Err(ObjectStoreError::CiphertextTooLarge);
        }
        match self.check_installed(workspace_id, object_id, object_bytes, object_sha256) {
            Ok(true) => return Ok(Installed::AlreadyPresent),
            Ok(false) => return Err(ObjectStoreError::ObjectAlreadyExists),
            Err(ObjectStoreError::ObjectNotFound) => {}
            Err(error) => return Err(error),
        }
        let mut input = open_regular(source)?;
        self.publish(workspace_id, object_id, |temporary| {
            let mut output = HashingWriter::new(temporary, object_bytes);
            std::io::copy(&mut input, &mut output)
                .map_err(|_| ObjectStoreError::ObjectMetadataMismatch)?;
            if output.finish() != (object_bytes, object_sha256) {
                return Err(ObjectStoreError::ObjectMetadataMismatch);
            }
            Ok(())
        })?;
        Ok(Installed::New)
    }

    /// Whether the stored ciphertext matches. A missing object is an error, and
    /// so is one in a shared root that the group can no longer read.
    pub fn check_installed(
        &self,
        workspace_id: Uuid,
        object_id: Uuid,
        object_bytes: u64,
        object_sha256: [u8; 32],
    ) -> Result<bool, ObjectStoreError> {
        let file = self.open_object(workspace_id, object_id)?;
        self.check_shared_entry(workspace_id, object_id, &file)?;
        Ok(hash_file(file, self.limits.max_ciphertext_bytes)? == (object_bytes, object_sha256))
    }

    /// In a shared root, an object counts as stored only while it and its two
    /// directories keep the permissions the group reads it through.
    fn check_shared_entry(
        &self,
        workspace_id: Uuid,
        object_id: Uuid,
        file: &File,
    ) -> Result<(), ObjectStoreError> {
        if self.layout == RootLayout::Private {
            return Ok(());
        }
        let path = self.object_path(workspace_id, object_id);
        for directory in path.ancestors().skip(1).take(2) {
            let metadata =
                fs::symlink_metadata(directory).map_err(|_| ObjectStoreError::Filesystem)?;
            if !self.layout.accepts_directory(&metadata) {
                return Err(ObjectStoreError::InvalidRootPermissions);
            }
        }
        let metadata = file.metadata().map_err(|_| ObjectStoreError::Filesystem)?;
        if self.layout.accepts_object(&metadata) {
            Ok(())
        } else {
            Err(ObjectStoreError::InvalidRootPermissions)
        }
    }

    /// First pass of delivery: hash the whole ciphertext of one open file and
    /// require the database size and SHA-256. The same descriptor is then
    /// decrypted, so a later rename cannot swap in another file.
    pub fn open_verified(
        &self,
        workspace_id: Uuid,
        object_id: Uuid,
        expected: ExpectedObject,
    ) -> Result<VerifiedCiphertext, ObjectStoreError> {
        self.open_verified_unless(workspace_id, object_id, expected, &|| false)
    }

    /// `open_verified` that stops with `Cancelled` between reads once
    /// `cancelled` returns true.
    pub fn open_verified_unless(
        &self,
        workspace_id: Uuid,
        object_id: Uuid,
        expected: ExpectedObject,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<VerifiedCiphertext, ObjectStoreError> {
        if expected.content_bytes > self.limits.max_plaintext_bytes
            || expected.object_bytes > self.limits.max_ciphertext_bytes
        {
            return Err(ObjectStoreError::PlaintextTooLarge);
        }
        let mut file = self.open_object(workspace_id, object_id)?;
        let measured =
            hash_reader_unless(&mut file, expected.object_bytes, cancelled).map_err(|error| {
                match error {
                    ObjectStoreError::Cancelled => error,
                    _ => ObjectStoreError::ObjectMetadataMismatch,
                }
            })?;
        if measured != (expected.object_bytes, expected.object_sha256) {
            return Err(ObjectStoreError::ObjectMetadataMismatch);
        }
        file.seek(SeekFrom::Start(0))
            .map_err(|_| ObjectStoreError::Filesystem)?;
        Ok(VerifiedCiphertext { file, expected })
    }

    /// Verify ciphertext and plaintext completely and return the plaintext.
    /// Only for objects small enough to hold in memory.
    pub fn read_verified(
        &self,
        workspace_id: Uuid,
        object_id: Uuid,
        identity: &x25519::Identity,
        expected: ExpectedObject,
        max_bytes: u64,
    ) -> Result<Vec<u8>, ObjectStoreError> {
        if expected.content_bytes > max_bytes {
            return Err(ObjectStoreError::PlaintextTooLarge);
        }
        let mut chunks = self
            .open_verified(workspace_id, object_id, expected)?
            .decrypt(identity)?;
        let mut plaintext = Vec::with_capacity(expected.content_bytes as usize);
        while let Some(chunk) = chunks.next_chunk()? {
            plaintext.extend_from_slice(&chunk.bytes);
        }
        Ok(plaintext)
    }

    fn publish<T>(
        &self,
        workspace_id: Uuid,
        object_id: Uuid,
        write: impl FnOnce(&mut File) -> Result<T, ObjectStoreError>,
    ) -> Result<T, ObjectStoreError> {
        let directory = self.ensure_shard_dir(workspace_id, object_id)?;
        let destination = self.object_path(workspace_id, object_id);
        match fs::symlink_metadata(&destination) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(ObjectStoreError::SymlinkRejected);
            }
            Ok(_) => return Err(ObjectStoreError::ObjectAlreadyExists),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(ObjectStoreError::Filesystem),
        }
        let (temporary_path, mut temporary) = create_temporary(&directory, object_id)?;
        let result = (|| {
            let value = write(&mut temporary)?;
            self.layout.finish_object(&temporary)?;
            temporary
                .sync_all()
                .map_err(|_| ObjectStoreError::AtomicPublishFailed)?;
            // Hard-linking the fully synced temporary file publishes the
            // destination atomically and fails without replacement if a
            // competing writer won the object name.
            fs::hard_link(&temporary_path, &destination).map_err(|error| {
                if error.kind() == std::io::ErrorKind::AlreadyExists {
                    ObjectStoreError::ObjectAlreadyExists
                } else {
                    ObjectStoreError::AtomicPublishFailed
                }
            })?;
            fs::remove_file(&temporary_path).map_err(|_| ObjectStoreError::AtomicPublishFailed)?;
            sync_dir(&directory)?;
            Ok(value)
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temporary_path);
        }
        result
    }
}

/// An object whose ciphertext matched the database before decryption.
pub struct VerifiedCiphertext {
    file: File,
    expected: ExpectedObject,
}

impl VerifiedCiphertext {
    pub fn decrypt(self, identity: &x25519::Identity) -> Result<PlaintextChunks, ObjectStoreError> {
        let reader = decrypt_reader(self.file, identity)?;
        PlaintextChunks::new(reader, self.expected)
    }
}

/// One decrypted chunk. `last` is set only after the whole plaintext matched
/// the expected size and SHA-256.
pub struct PlaintextChunk {
    pub bytes: Vec<u8>,
    pub last: bool,
}

/// Chunked decryption that holds one chunk back. Every chunk is authenticated
/// by age. The final chunk is returned only after the complete plaintext
/// matched the database, so a mismatching stream always ends short.
pub struct PlaintextChunks {
    reader: Box<dyn Read + Send>,
    expected: ExpectedObject,
    hash: Option<Sha256>,
    total: u64,
    held: Option<Vec<u8>>,
}

impl PlaintextChunks {
    fn new(
        mut reader: Box<dyn Read + Send>,
        expected: ExpectedObject,
    ) -> Result<Self, ObjectStoreError> {
        let first = read_chunk(&mut reader)?;
        let mut value = Self {
            reader,
            expected,
            hash: Some(Sha256::new()),
            total: 0,
            held: None,
        };
        value.absorb(&first)?;
        value.held = Some(first);
        Ok(value)
    }

    fn absorb(&mut self, chunk: &[u8]) -> Result<(), ObjectStoreError> {
        self.total += chunk.len() as u64;
        if self.total > self.expected.content_bytes {
            return Err(ObjectStoreError::PlaintextMetadataMismatch);
        }
        if let Some(hash) = self.hash.as_mut() {
            hash.update(chunk);
        }
        Ok(())
    }

    /// `Ok(None)` follows the last chunk. After an error nothing more is
    /// returned.
    pub fn next_chunk(&mut self) -> Result<Option<PlaintextChunk>, ObjectStoreError> {
        let Some(held) = self.held.take() else {
            return Ok(None);
        };
        let next = read_chunk(&mut self.reader)?;
        if !next.is_empty() {
            self.absorb(&next)?;
            self.held = Some(next);
            return Ok(Some(PlaintextChunk {
                bytes: held,
                last: false,
            }));
        }
        let digest = self
            .hash
            .take()
            .map(finalize)
            .ok_or(ObjectStoreError::DecryptionFailed)?;
        if self.total != self.expected.content_bytes || digest != self.expected.content_sha256 {
            return Err(ObjectStoreError::PlaintextMetadataMismatch);
        }
        Ok(Some(PlaintextChunk {
            bytes: held,
            last: true,
        }))
    }
}

/// Decrypt one ciphertext file completely, without keeping the plaintext, and
/// report what it contains. The file must name exactly two X25519 recipients.
pub fn inspect_ciphertext(
    path: &Path,
    identity: &x25519::Identity,
    limits: ObjectLimits,
) -> Result<SealedObject, ObjectStoreError> {
    let limits = limits.validate()?;
    let (object_bytes, object_sha256) =
        hash_file(open_regular(path)?, limits.max_ciphertext_bytes)?;
    if x25519_recipient_count(open_regular(path)?)? != 2 {
        return Err(ObjectStoreError::RecipientMismatch);
    }
    let mut reader = decrypt_reader(open_regular(path)?, identity)?;
    let mut hash = Sha256::new();
    let mut kind = KindDetector::new();
    let mut total = 0_u64;
    loop {
        let chunk = read_chunk(&mut reader)?;
        if chunk.is_empty() {
            break;
        }
        total += chunk.len() as u64;
        if total > limits.max_plaintext_bytes {
            return Err(ObjectStoreError::PlaintextTooLarge);
        }
        hash.update(&chunk);
        kind.update(&chunk);
    }
    Ok(SealedObject {
        content_bytes: total,
        content_sha256: finalize(hash),
        content_kind: kind.finish(),
        object_bytes,
        object_sha256,
    })
}

/// Count X25519 stanzas in an age v1 header. Any other stanza except the
/// format's random `-grease` stanza is refused.
fn x25519_recipient_count(file: File) -> Result<usize, ObjectStoreError> {
    let mut reader = BufReader::new(file.take(MAX_HEADER_BYTES as u64));
    let mut line = Vec::new();
    let mut count = 0;
    let mut first = true;
    loop {
        line.clear();
        let read = reader
            .read_until(b'\n', &mut line)
            .map_err(|_| ObjectStoreError::Filesystem)?;
        if read == 0 || line.last() != Some(&b'\n') {
            return Err(ObjectStoreError::DecryptionFailed);
        }
        line.pop();
        if first {
            if line != b"age-encryption.org/v1" {
                return Err(ObjectStoreError::DecryptionFailed);
            }
            first = false;
        } else if line.starts_with(b"---") {
            return Ok(count);
        } else if let Some(stanza) = line.strip_prefix(b"-> ") {
            let tag = stanza.split(|byte| *byte == b' ').next().unwrap_or(stanza);
            if tag == b"X25519" {
                count += 1;
            } else if !tag.ends_with(b"-grease") {
                return Err(ObjectStoreError::RecipientMismatch);
            }
        }
    }
}

fn decrypt_reader(
    file: File,
    identity: &x25519::Identity,
) -> Result<Box<dyn Read + Send>, ObjectStoreError> {
    let decryptor =
        age::Decryptor::new_buffered(BufReader::with_capacity(STREAM_CHUNK_BYTES, file))
            .map_err(|_| ObjectStoreError::DecryptionFailed)?;
    let reader = decryptor
        .decrypt(std::iter::once(identity as &dyn age::Identity))
        .map_err(|_| ObjectStoreError::DecryptionFailed)?;
    Ok(Box::new(reader))
}

/// Read up to one full chunk. An empty result means the authenticated end of
/// the stream; truncation and tampering are errors.
fn read_chunk(reader: &mut dyn Read) -> Result<Vec<u8>, ObjectStoreError> {
    let mut chunk = vec![0_u8; STREAM_CHUNK_BYTES];
    let mut filled = 0;
    while filled < chunk.len() {
        match reader.read(&mut chunk[filled..]) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return Err(ObjectStoreError::DecryptionFailed),
        }
    }
    chunk.truncate(filled);
    Ok(chunk)
}

pub(crate) fn open_regular(path: &Path) -> Result<File, ObjectStoreError> {
    let metadata = fs::symlink_metadata(path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            ObjectStoreError::ObjectNotFound
        } else {
            ObjectStoreError::Filesystem
        }
    })?;
    if metadata.file_type().is_symlink() {
        return Err(ObjectStoreError::SymlinkRejected);
    }
    if !metadata.is_file() {
        return Err(ObjectStoreError::Filesystem);
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NOFOLLOW);
    options.open(path).map_err(|_| ObjectStoreError::Filesystem)
}

fn hash_file(file: File, max_bytes: u64) -> Result<(u64, [u8; 32]), ObjectStoreError> {
    let mut file = file;
    hash_reader(&mut file, max_bytes)
}

fn hash_reader(reader: &mut dyn Read, max_bytes: u64) -> Result<(u64, [u8; 32]), ObjectStoreError> {
    hash_reader_unless(reader, max_bytes, &|| false)
}

fn hash_reader_unless(
    reader: &mut dyn Read,
    max_bytes: u64,
    cancelled: &dyn Fn() -> bool,
) -> Result<(u64, [u8; 32]), ObjectStoreError> {
    let mut buffer = vec![0_u8; STREAM_CHUNK_BYTES * 4];
    let mut hash = Sha256::new();
    let mut total = 0_u64;
    loop {
        if cancelled() {
            return Err(ObjectStoreError::Cancelled);
        }
        let read = reader
            .read(&mut buffer)
            .map_err(|_| ObjectStoreError::Filesystem)?;
        if read == 0 {
            return Ok((total, finalize(hash)));
        }
        total += read as u64;
        if total > max_bytes {
            return Err(ObjectStoreError::CiphertextTooLarge);
        }
        hash.update(&buffer[..read]);
    }
}

struct HashingWriter<W: Write> {
    inner: W,
    hash: Sha256,
    total: u64,
    limit: u64,
}

impl<W: Write> HashingWriter<W> {
    fn new(inner: W, limit: u64) -> Self {
        Self {
            inner,
            hash: Sha256::new(),
            total: 0,
            limit,
        }
    }

    fn finish(self) -> (u64, [u8; 32]) {
        (self.total, finalize(self.hash))
    }
}

impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if self.total + bytes.len() as u64 > self.limit {
            return Err(std::io::Error::other("object_size_limit"));
        }
        let written = self.inner.write(bytes)?;
        self.hash.update(&bytes[..written]);
        self.total += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

fn finalize(hash: Sha256) -> [u8; 32] {
    let mut output = [0_u8; 32];
    output.copy_from_slice(&hash.finalize());
    output
}

fn ensure_object_dir(
    layout: RootLayout,
    path: &Path,
    parent: &Path,
) -> Result<(), ObjectStoreError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                Err(ObjectStoreError::SymlinkRejected)
            } else if !metadata.is_dir() {
                Err(ObjectStoreError::InvalidRootDirectory)
            } else if !layout.accepts_directory(&metadata) {
                Err(ObjectStoreError::InvalidRootPermissions)
            } else {
                Ok(())
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            match fs::create_dir(path) {
                Ok(()) => {
                    crate::set_mode(path, layout.directory_mode())?;
                    if layout != RootLayout::Private {
                        // chmod drops setgid, without an error, when this
                        // process is not in the group of the directory.
                        let metadata =
                            fs::symlink_metadata(path).map_err(|_| ObjectStoreError::Filesystem)?;
                        if !layout.accepts_directory(&metadata) {
                            // Just created and still empty.
                            let _ = fs::remove_dir(path);
                            return Err(ObjectStoreError::InvalidRootPermissions);
                        }
                    }
                    sync_dir(parent)
                }
                // A concurrent writer created it; check it like any other.
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    ensure_object_dir(layout, path, parent)
                }
                Err(_) => Err(ObjectStoreError::Filesystem),
            }
        }
        Err(_) => Err(ObjectStoreError::Filesystem),
    }
}

fn sync_dir(path: &Path) -> Result<(), ObjectStoreError> {
    File::open(path)
        .and_then(|directory| directory.sync_all())
        .map_err(|_| ObjectStoreError::AtomicPublishFailed)
}

fn create_temporary(
    directory: &Path,
    object_id: Uuid,
) -> Result<(PathBuf, File), ObjectStoreError> {
    for _ in 0..TEMP_ATTEMPTS {
        let path = directory.join(format!(".{object_id}.tmp-{}", Uuid::new_v4()));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        match options.open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return Err(ObjectStoreError::AtomicPublishFailed),
        }
    }
    Err(ObjectStoreError::AtomicPublishFailed)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{
        os::unix::fs::{MetadataExt, PermissionsExt},
        process::{Command, Stdio},
    };

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            let path = std::env::temp_dir()
                .canonicalize()
                .expect("canonical temp")
                .join(format!("slacklogger-root-{}", Uuid::new_v4()));
            fs::create_dir(&path).expect("test dir");
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).expect("mode");
            Self(path)
        }

        fn sub(&self, name: &str) -> PathBuf {
            let path = self.0.join(name);
            fs::create_dir(&path).expect("sub dir");
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).expect("mode");
            path
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct Keys {
        service: x25519::Identity,
        recovery: x25519::Identity,
    }

    impl Keys {
        fn new() -> Self {
            Self {
                service: x25519::Identity::generate(),
                recovery: x25519::Identity::generate(),
            }
        }

        fn pair(&self) -> RecipientPair {
            RecipientPair::new(self.service.to_public(), self.recovery.to_public()).expect("pair")
        }
    }

    fn set_test_mode(path: &Path, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("test mode");
    }

    /// Permission and special bits, and the group.
    fn mode_and_group(path: &Path) -> (u32, u32) {
        let metadata = fs::symlink_metadata(path).expect("metadata");
        (metadata.mode() & 0o7777, metadata.gid())
    }

    /// A group of this process other than the one new files get, when it has
    /// one, so that taking the root's group is really observed.
    fn another_group(own: u32) -> Option<u32> {
        let output = Command::new("id").arg("-G").output().expect("id -G");
        String::from_utf8(output.stdout)
            .expect("group list")
            .split_whitespace()
            .map(|value| value.parse::<u32>().expect("group id"))
            .find(|group| *group != own)
    }

    fn shared_root(dir: &TestDir) -> (ObjectRoot, PathBuf, u32) {
        let path = dir.sub("shared");
        let own = mode_and_group(&path).1;
        let group = another_group(own).unwrap_or(own);
        std::os::unix::fs::chown(&path, None, Some(group)).expect("root group");
        set_test_mode(&path, 0o2750);
        assert_eq!(mode_and_group(&path), (0o2750, group));
        let root =
            ObjectRoot::open(&path, ObjectLimits::for_plaintext(1 << 20)).expect("shared root");
        (root, path, group)
    }

    /// Every entry below `directory`, directories included.
    fn entries(directory: &Path) -> Vec<PathBuf> {
        let mut found = Vec::new();
        for entry in fs::read_dir(directory).expect("read dir") {
            let path = entry.expect("entry").path();
            if path.is_dir() {
                found.extend(entries(&path));
            }
            found.push(path);
        }
        found
    }

    fn files(directory: &Path) -> usize {
        entries(directory).iter().filter(|p| p.is_file()).count()
    }

    /// Two object IDs in the same two-character directory.
    const SHARD_NEIGHBOURS: [Uuid; 2] = [
        Uuid::from_u128(0xab00_0000_0000_4000_8000_0000_0000_0001),
        Uuid::from_u128(0xab00_0000_0000_4000_8000_0000_0000_0002),
    ];

    #[test]
    fn a_root_is_private_or_setgid_shared() {
        let dir = TestDir::new();
        let path = dir.sub("objects");
        let open = || ObjectRoot::open(&path, ObjectLimits::default()).map(|root| root.layout);
        // 2700 has always counted as private: only the owner can use it.
        for mode in [0o700, 0o2700] {
            set_test_mode(&path, mode);
            assert_eq!(open(), Ok(RootLayout::Private), "{mode:o}");
        }
        set_test_mode(&path, 0o2750);
        assert!(matches!(open(), Ok(RootLayout::Shared { .. })));
        for mode in [
            0o750, 0o770, 0o2770, 0o755, 0o2755, 0o2751, 0o710, 0o2710, 0o2740, 0o3750, 0o6750,
            0o500,
        ] {
            set_test_mode(&path, mode);
            assert_eq!(
                open(),
                Err(ObjectStoreError::InvalidRootPermissions),
                "{mode:o}"
            );
        }
        set_test_mode(&path, 0o700);
    }

    #[test]
    fn a_private_root_stays_owner_only() {
        let dir = TestDir::new();
        let root = open_root(&dir, 1 << 20);
        let keys = Keys::new();
        let (workspace, object) = (Uuid::new_v4(), Uuid::new_v4());
        root.seal(workspace, object, &keys.pair(), &mut &b"synthetic"[..])
            .expect("seal");
        let path = root.object_path(workspace, object);
        let shard = path.parent().expect("shard");
        assert_eq!(mode_and_group(&path).0, 0o600);
        for directory in [shard, shard.parent().expect("workspace")] {
            assert_eq!(mode_and_group(directory).0, 0o700);
        }
        // As before, a group-readable directory below a private root is refused.
        set_test_mode(shard, 0o2750);
        assert_eq!(
            root.seal(workspace, object, &keys.pair(), &mut &b"synthetic"[..]),
            Err(ObjectStoreError::InvalidRootPermissions)
        );
    }

    #[test]
    fn a_shared_root_stores_group_readable_objects_in_its_group() {
        let dir = TestDir::new();
        let (root, root_path, group) = shared_root(&dir);
        let keys = Keys::new();
        let workspace = Uuid::new_v4();
        // The second object takes the directories the first one created.
        let sealed = SHARD_NEIGHBOURS.map(|object| {
            root.seal(workspace, object, &keys.pair(), &mut &b"synthetic"[..])
                .expect("seal")
        });
        let paths = SHARD_NEIGHBOURS.map(|object| root.object_path(workspace, object));
        let shard = paths[0].parent().expect("shard");
        for directory in [shard, shard.parent().expect("workspace")] {
            assert_eq!(mode_and_group(directory), (0o2750, group));
        }
        for path in &paths {
            assert_eq!(mode_and_group(path), (0o640, group));
        }
        assert_eq!(files(&root_path), 2, "no temporary file is left");
        let plaintext = root
            .read_verified(
                workspace,
                SHARD_NEIGHBOURS[0],
                &keys.service,
                sealed[0].expected(),
                1 << 20,
            )
            .expect("read");
        assert_eq!(plaintext, b"synthetic");
        // An installed copy gets the same permissions, once.
        let source = dir.0.join("source.age");
        fs::copy(&paths[0], &source).expect("source");
        set_test_mode(&source, 0o600);
        let (copy, facts) = (Uuid::new_v4(), sealed[0]);
        for expected in [Installed::New, Installed::AlreadyPresent] {
            assert_eq!(
                root.install(
                    workspace,
                    copy,
                    &source,
                    facts.object_bytes,
                    facts.object_sha256
                ),
                Ok(expected)
            );
        }
        assert_eq!(
            mode_and_group(&root.object_path(workspace, copy)),
            (0o640, group)
        );
    }

    #[test]
    fn a_shared_object_is_owner_only_while_it_is_written() {
        let dir = TestDir::new();
        let (root, root_path, group) = shared_root(&dir);
        let (workspace, object) = (Uuid::new_v4(), Uuid::new_v4());
        root.publish(workspace, object, |temporary| {
            let metadata = temporary.metadata().expect("temporary");
            assert_eq!(metadata.mode() & 0o077, 0, "not readable by the group yet");
            let temporaries: Vec<_> = entries(&root_path)
                .into_iter()
                .filter(|path| path.is_file())
                .collect();
            let name = temporaries[0].file_name().expect("name").to_string_lossy();
            assert!(name.starts_with(&format!(".{object}.tmp-")), "{name}");
            temporary
                .write_all(b"synthetic")
                .map_err(|_| ObjectStoreError::Filesystem)
        })
        .expect("publish");
        assert_eq!(
            mode_and_group(&root.object_path(workspace, object)),
            (0o640, group)
        );
        assert_eq!(files(&root_path), 1);
    }

    #[test]
    fn a_shared_root_refuses_directories_with_other_permissions_or_group() {
        let keys = Keys::new();
        for (level, mode, own_group) in [
            (0, 0o700, false),
            (0, 0o2700, false),
            (0, 0o750, false),
            (0, 0o2770, false),
            (0, 0o2755, false),
            (1, 0o700, false),
            (1, 0o750, false),
            (0, 0o2750, true),
            (1, 0o2750, true),
        ] {
            let dir = TestDir::new();
            let (root, root_path, group) = shared_root(&dir);
            let own = mode_and_group(&dir.0).1;
            if own_group && own == group {
                continue; // no second group to tell apart
            }
            let (workspace, object) = (Uuid::new_v4(), Uuid::new_v4());
            let path = root.object_path(workspace, object);
            let shard = path.parent().expect("shard");
            let workspace_dir = shard.parent().expect("workspace");
            for (index, directory) in [workspace_dir, shard].into_iter().enumerate() {
                if index > level {
                    break;
                }
                fs::create_dir(directory).expect("directory");
                if index == level {
                    if own_group {
                        std::os::unix::fs::chown(directory, None, Some(own)).expect("chown");
                    }
                    set_test_mode(directory, mode);
                } else {
                    set_test_mode(directory, 0o2750);
                }
            }
            assert_eq!(
                root.seal(workspace, object, &keys.pair(), &mut &b"synthetic"[..]),
                Err(ObjectStoreError::InvalidRootPermissions),
                "level={level} mode={mode:o} own_group={own_group}"
            );
            assert_eq!(files(&root_path), 0);
        }
    }

    #[test]
    fn a_shared_root_does_not_count_an_object_its_group_cannot_read() {
        let dir = TestDir::new();
        let (root, _, _) = shared_root(&dir);
        let keys = Keys::new();
        let (workspace, object) = (Uuid::new_v4(), Uuid::new_v4());
        let sealed = root
            .seal(workspace, object, &keys.pair(), &mut &b"synthetic"[..])
            .expect("seal");
        let path = root.object_path(workspace, object);
        let shard = path.parent().expect("shard").to_owned();
        let workspace_dir = shard.parent().expect("workspace").to_owned();
        let source = dir.0.join("source.age");
        fs::copy(&path, &source).expect("source");
        let check =
            || root.check_installed(workspace, object, sealed.object_bytes, sealed.object_sha256);
        let install = || {
            root.install(
                workspace,
                object,
                &source,
                sealed.object_bytes,
                sealed.object_sha256,
            )
        };
        for (entry, wrong, right) in [
            (&path, 0o600, 0o640),
            (&path, 0o644, 0o640),
            (&path, 0o660, 0o640),
            (&shard, 0o700, 0o2750),
            (&workspace_dir, 0o750, 0o2750),
        ] {
            set_test_mode(entry, wrong);
            assert_eq!(
                check(),
                Err(ObjectStoreError::InvalidRootPermissions),
                "{wrong:o}"
            );
            assert_eq!(
                install(),
                Err(ObjectStoreError::InvalidRootPermissions),
                "{wrong:o}"
            );
            set_test_mode(entry, right);
            assert_eq!(check(), Ok(true));
            assert_eq!(install(), Ok(Installed::AlreadyPresent));
        }
    }

    /// Run by `tests/foreign_group_namespace.sh`, which prepares a 2750 root of
    /// a group that this process does or does not belong to, or one holding a
    /// directory of another owner. None of that can be set up without root.
    #[test]
    #[ignore = "needs the user namespace of tests/foreign_group_namespace.sh"]
    fn shared_root_in_a_prepared_namespace() {
        let path = PathBuf::from(std::env::var_os("SLACKLOGGER_SHARED_ROOT").expect("root"));
        let stored = match std::env::var("SLACKLOGGER_SHARED_EXPECT").as_deref() {
            Ok("stored") => true,
            Ok("refused") => false,
            _ => panic!("SLACKLOGGER_SHARED_EXPECT is stored or refused"),
        };
        let (mode, group) = mode_and_group(&path);
        assert_eq!(mode, 0o2750);
        let root = ObjectRoot::open(&path, ObjectLimits::for_plaintext(1 << 20)).expect("root");
        let keys = Keys::new();
        let (workspace, object) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let before = entries(&path);
        let result = root.seal(workspace, object, &keys.pair(), &mut &b"synthetic"[..]);
        if stored {
            result.expect("a member stores objects");
            let object = root.object_path(workspace, object);
            assert_eq!(mode_and_group(&object), (0o640, group));
            let shard = object.parent().expect("shard");
            assert_eq!(mode_and_group(shard), (0o2750, group));
        } else {
            assert_eq!(result, Err(ObjectStoreError::InvalidRootPermissions));
            assert_eq!(entries(&path), before, "nothing is stored or left behind");
        }
    }

    fn open_root(dir: &TestDir, limit: u64) -> ObjectRoot {
        ObjectRoot::open(dir.sub("objects"), ObjectLimits::for_plaintext(limit)).expect("root")
    }

    /// Deterministic synthetic bytes that do not repeat at chunk boundaries.
    fn synthetic(length: usize) -> Vec<u8> {
        (0..length)
            .map(|index| ((index * 31 + index / 65_537) % 251) as u8)
            .collect()
    }

    fn drain(mut chunks: PlaintextChunks) -> (Vec<u8>, Result<bool, ObjectStoreError>) {
        let mut received = Vec::new();
        let mut saw_last = false;
        loop {
            match chunks.next_chunk() {
                Ok(Some(chunk)) => {
                    received.extend_from_slice(&chunk.bytes);
                    saw_last |= chunk.last;
                }
                Ok(None) => return (received, Ok(saw_last)),
                Err(error) => return (received, Err(error)),
            }
        }
    }

    #[test]
    fn sealed_objects_open_with_service_and_recovery_keys() {
        let dir = TestDir::new();
        let root = open_root(&dir, 8 << 20);
        let keys = Keys::new();
        let (workspace, object) = (Uuid::new_v4(), Uuid::new_v4());
        let plaintext = synthetic(3 * STREAM_CHUNK_BYTES + 17);
        let sealed = root
            .seal(workspace, object, &keys.pair(), &mut plaintext.as_slice())
            .expect("seal");
        assert_eq!(sealed.content_bytes, plaintext.len() as u64);
        assert_eq!(
            sealed.content_sha256,
            <[u8; 32]>::from(Sha256::digest(&plaintext))
        );
        let path = root.object_path(workspace, object);
        assert!(path.ends_with(Path::new(&object.to_string()[..2]).join(format!("{object}.age"))));
        assert_eq!(
            fs::metadata(&path).expect("metadata").permissions().mode() & 0o777,
            0o600
        );
        let stored = fs::read(&path).expect("ciphertext");
        assert_eq!(sealed.object_bytes, stored.len() as u64);
        assert_eq!(
            sealed.object_sha256,
            <[u8; 32]>::from(Sha256::digest(&stored))
        );
        for identity in [&keys.service, &keys.recovery] {
            assert_eq!(
                inspect_ciphertext(&path, identity, root.limits()).expect("inspect"),
                sealed
            );
            assert_eq!(
                root.read_verified(workspace, object, identity, sealed.expected(), 8 << 20)
                    .expect("read"),
                plaintext
            );
        }
        assert_eq!(
            root.read_verified(
                workspace,
                object,
                &x25519::Identity::generate(),
                sealed.expected(),
                8 << 20
            ),
            Err(ObjectStoreError::DecryptionFailed)
        );
        assert_eq!(
            root.read_verified(workspace, object, &keys.service, sealed.expected(), 1024),
            Err(ObjectStoreError::PlaintextTooLarge)
        );
        assert_eq!(
            root.seal(workspace, object, &keys.pair(), &mut &b"again"[..]),
            Err(ObjectStoreError::ObjectAlreadyExists)
        );
    }

    #[test]
    fn a_cancelled_first_pass_stops_between_reads() {
        let dir = TestDir::new();
        let root = open_root(&dir, 8 << 20);
        let keys = Keys::new();
        let (workspace, object) = (Uuid::new_v4(), Uuid::new_v4());
        let content = synthetic(16 * STREAM_CHUNK_BYTES);
        let sealed = root
            .seal(workspace, object, &keys.pair(), &mut &content[..])
            .expect("seal");
        let reads = std::cell::Cell::new(0);
        let result = root.open_verified_unless(workspace, object, sealed.expected(), &|| {
            reads.set(reads.get() + 1);
            reads.get() > 2
        });
        assert_eq!(result.err(), Some(ObjectStoreError::Cancelled));
        assert_eq!(reads.get(), 3, "nothing is read after cancellation");
        assert!(
            root.open_verified_unless(workspace, object, sealed.expected(), &|| false)
                .is_ok()
        );
    }

    #[test]
    fn empty_and_chunk_aligned_objects_round_trip() {
        let dir = TestDir::new();
        let root = open_root(&dir, 8 << 20);
        let keys = Keys::new();
        for length in [0, STREAM_CHUNK_BYTES, 2 * STREAM_CHUNK_BYTES] {
            let (workspace, object) = (Uuid::new_v4(), Uuid::new_v4());
            let plaintext = synthetic(length);
            let sealed = root
                .seal(workspace, object, &keys.pair(), &mut plaintext.as_slice())
                .expect("seal");
            let chunks = root
                .open_verified(workspace, object, sealed.expected())
                .expect("verified")
                .decrypt(&keys.service)
                .expect("decrypt");
            let (received, end) = drain(chunks);
            assert_eq!(end, Ok(true));
            assert_eq!(received, plaintext);
        }
    }

    #[test]
    fn tamper_truncation_and_swapped_files_fail_before_decryption() {
        let dir = TestDir::new();
        let root = open_root(&dir, 8 << 20);
        let keys = Keys::new();
        let workspace = Uuid::new_v4();
        let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
        let sealed_first = root
            .seal(workspace, first, &keys.pair(), &mut &b"first synthetic"[..])
            .expect("first");
        root.seal(
            workspace,
            second,
            &keys.pair(),
            &mut &b"other synthetic"[..],
        )
        .expect("second");
        let path = root.object_path(workspace, first);
        let original = fs::read(&path).expect("original");

        let mut flipped = original.clone();
        *flipped.last_mut().expect("bytes") ^= 1;
        let truncated = original[..original.len() - 1].to_vec();
        let mut longer = original.clone();
        longer.push(0);
        let swapped = fs::read(root.object_path(workspace, second)).expect("second bytes");
        for replacement in [flipped, truncated, longer, swapped] {
            fs::write(&path, replacement).expect("replace");
            assert_eq!(
                root.open_verified(workspace, first, sealed_first.expected())
                    .err(),
                Some(ObjectStoreError::ObjectMetadataMismatch)
            );
        }
    }

    #[test]
    fn a_stream_that_does_not_match_never_returns_its_last_chunk() {
        let dir = TestDir::new();
        let root = open_root(&dir, 8 << 20);
        let keys = Keys::new();
        let (workspace, object) = (Uuid::new_v4(), Uuid::new_v4());
        let plaintext = synthetic(5 * STREAM_CHUNK_BYTES + 99);
        let sealed = root
            .seal(workspace, object, &keys.pair(), &mut plaintext.as_slice())
            .expect("seal");

        // A database digest that disagrees with the content.
        let mut wrong = sealed.expected();
        wrong.content_sha256 = [7; 32];
        let (received, end) = drain(
            root.open_verified(workspace, object, wrong)
                .expect("ciphertext matches")
                .decrypt(&keys.service)
                .expect("decrypt"),
        );
        assert_eq!(end, Err(ObjectStoreError::PlaintextMetadataMismatch));
        assert_eq!(received.len(), 5 * STREAM_CHUNK_BYTES);

        // Corrupt a middle chunk and make the expected ciphertext digest match
        // it, so that only the per-chunk authentication can catch it.
        let path = root.object_path(workspace, object);
        let mut bytes = fs::read(&path).expect("bytes");
        let middle = bytes.len() - 2 * STREAM_CHUNK_BYTES;
        bytes[middle] ^= 1;
        fs::write(&path, &bytes).expect("corrupt");
        let mut corrupted = sealed.expected();
        corrupted.object_sha256 = Sha256::digest(&bytes).into();
        let (received, end) = drain(
            root.open_verified(workspace, object, corrupted)
                .expect("ciphertext digest")
                .decrypt(&keys.service)
                .expect("header"),
        );
        assert_eq!(end, Err(ObjectStoreError::DecryptionFailed));
        assert!(received.len() < plaintext.len());
        assert_eq!(&plaintext[..received.len()], received.as_slice());
    }

    #[test]
    fn oversized_sources_publish_nothing() {
        let dir = TestDir::new();
        let root = open_root(&dir, 100);
        let keys = Keys::new();
        let (workspace, object) = (Uuid::new_v4(), Uuid::new_v4());
        assert_eq!(
            root.seal(
                workspace,
                object,
                &keys.pair(),
                &mut synthetic(101).as_slice()
            ),
            Err(ObjectStoreError::PlaintextTooLarge)
        );
        let shard = root.object_path(workspace, object);
        assert_eq!(
            fs::read_dir(shard.parent().expect("shard"))
                .expect("list")
                .count(),
            0
        );
        assert!(matches!(
            ObjectRoot::open(
                dir.sub("too-large"),
                ObjectLimits::for_plaintext(crate::HARD_MAX_PLAINTEXT_BYTES + 1)
            ),
            Err(ObjectStoreError::InvalidLimits)
        ));
        assert_eq!(
            ObjectLimits::default().max_plaintext_bytes,
            crate::DEFAULT_MAX_PLAINTEXT_BYTES
        );
    }

    #[test]
    fn recipients_must_be_two_distinct_keys() {
        let dir = TestDir::new();
        let root = open_root(&dir, 1024);
        let identity = x25519::Identity::generate();
        assert_eq!(
            RecipientPair::new(identity.to_public(), identity.to_public()).err(),
            Some(ObjectStoreError::RecipientMismatch)
        );
        // A single-recipient file decrypts, but is refused as an attachment.
        let single = dir.0.join("single.age");
        fs::write(
            &single,
            age::encrypt(&identity.to_public(), b"synthetic").expect("encrypt"),
        )
        .expect("write");
        assert_eq!(
            inspect_ciphertext(&single, &identity, root.limits()).err(),
            Some(ObjectStoreError::RecipientMismatch)
        );
        assert!(parse_recipient("age1notakey").is_err());
    }

    #[test]
    fn installation_copies_verified_ciphertext_exactly_once() {
        let dir = TestDir::new();
        let source_root =
            ObjectRoot::open(dir.sub("source"), ObjectLimits::for_plaintext(1024)).expect("source");
        let root = open_root(&dir, 1024);
        let keys = Keys::new();
        let (workspace, object) = (Uuid::new_v4(), Uuid::new_v4());
        let sealed = source_root
            .seal(workspace, object, &keys.pair(), &mut &b"synthetic"[..])
            .expect("seal");
        let source = source_root.object_path(workspace, object);
        assert_eq!(
            root.install(workspace, object, &source, sealed.object_bytes, [1; 32]),
            Err(ObjectStoreError::ObjectMetadataMismatch)
        );
        assert_eq!(
            root.check_installed(workspace, object, sealed.object_bytes, sealed.object_sha256),
            Err(ObjectStoreError::ObjectNotFound)
        );
        for expected in [Installed::New, Installed::AlreadyPresent] {
            assert_eq!(
                root.install(
                    workspace,
                    object,
                    &source,
                    sealed.object_bytes,
                    sealed.object_sha256
                ),
                Ok(expected)
            );
        }
        // Different bytes already stored under this name are never replaced.
        assert_eq!(
            root.install(workspace, object, &source, sealed.object_bytes, [1; 32]),
            Err(ObjectStoreError::ObjectAlreadyExists)
        );
    }

    #[ignore = "requires the age CLI in PATH"]
    #[test]
    fn age_cli_files_for_two_recipients_are_accepted() {
        let dir = TestDir::new();
        let root = open_root(&dir, 8 << 20);
        let keys = Keys::new();
        let plaintext = synthetic(200_000);
        let input = dir.0.join("plain");
        let output = dir.0.join("cli.age");
        fs::write(&input, &plaintext).expect("input");
        let status = Command::new("age")
            .arg("-r")
            .arg(keys.service.to_public().to_string())
            .arg("-r")
            .arg(keys.recovery.to_public().to_string())
            .arg("-o")
            .arg(&output)
            .arg(&input)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("age CLI");
        assert!(status.success());
        for identity in [&keys.service, &keys.recovery] {
            let facts = inspect_ciphertext(&output, identity, root.limits()).expect("inspect");
            assert_eq!(facts.content_bytes, plaintext.len() as u64);
            assert_eq!(
                facts.content_sha256,
                <[u8; 32]>::from(Sha256::digest(&plaintext))
            );
        }
    }
}
