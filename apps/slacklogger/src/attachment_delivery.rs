//! Delivery of stored attachments to the browser.
//!
//! Authorization, the ledger lookup and the access log belong to the API. This
//! module holds the service key, reads one authorized object and produces the
//! response body.
//!
//! Content up to `memory_max_bytes` is decrypted and compared with the ledger
//! completely before any byte is returned, and is freed when the server takes
//! it too slowly. Larger content is compared in two
//! passes over one open file: the whole ciphertext first, then every age chunk
//! while it is sent. The last chunk is held until the plaintext matched, so a
//! mismatching download always ends short. Nothing here writes or removes an
//! object.

use std::{
    io,
    path::PathBuf,
    sync::{
        Arc, Mutex as StateMutex, PoisonError, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use archive_adapters::FileDeliveryRecord;
use archive_core::FileDelivery;
use archive_objects::{
    ExpectedObject, ObjectLimits, ObjectRoot, PlaintextChunk, PlaintextChunks, X25519Identity,
};
use async_trait::async_trait;
use axum::{
    body::{Body, Bytes},
    http::{HeaderValue, header},
    response::Response,
};
use tokio::{
    sync::{Mutex, OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch},
    time::Instant,
};
use uuid::Uuid;

use crate::attachment_key::KeySource;

const MIB: u64 = 1024 * 1024;
const FALLBACK_NAME: &str = "attachment.bin";
const MAX_NAME_BYTES: usize = 200;
const MAX_EXTENSION_BYTES: usize = 20;
const CHANNEL_CHUNKS: usize = 4;
/// The size of each piece of held plaintext given to the server.
const HELD_PIECE_BYTES: usize = 64 * 1024;
const TOKEN_RETRY: Duration = Duration::from_secs(300);
const TOKEN_RENEW_MIN: Duration = Duration::from_secs(60);
const TOKEN_RENEW_MAX: Duration = Duration::from_secs(24 * 60 * 60);

/// Bounds of one Web process.
#[derive(Clone, Copy, Debug)]
pub struct DeliveryLimits {
    /// Larger content is streamed instead of being held in memory.
    pub memory_max_bytes: u64,
    /// Plaintext that responses may hold in memory at the same time.
    pub memory_budget_bytes: u64,
    pub decrypt_slots: usize,
    pub stream_slots: usize,
    pub slot_wait: Duration,
    /// How often a running download is authorized again. The last chunk is
    /// always authorized again.
    pub recheck_interval: Duration,
    /// A download that cannot hand over one chunk for this long is ended.
    pub send_timeout: Duration,
    /// Content held in memory is freed, and its response ended, when the
    /// server takes no piece of it for this long.
    pub held_idle_timeout: Duration,
    /// The longest time content held in memory is kept for one response.
    pub held_deadline: Duration,
    /// How long after a failed key load the next one is tried.
    pub key_retry: Duration,
}

impl Default for DeliveryLimits {
    fn default() -> Self {
        Self {
            memory_max_bytes: 32 * MIB,
            memory_budget_bytes: 256 * MIB,
            decrypt_slots: 4,
            stream_slots: 2,
            slot_wait: Duration::from_secs(5),
            recheck_interval: Duration::from_secs(30),
            send_timeout: Duration::from_secs(300),
            held_idle_timeout: Duration::from_secs(60),
            held_deadline: Duration::from_secs(15 * 60),
            key_retry: Duration::from_secs(60),
        }
    }
}

/// Fixed categories. No path, key, digest or storage error leaves this module.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeliveryError {
    /// Every slot stayed in use.
    Busy,
    Unavailable,
}

/// Asked while a download is running.
#[async_trait]
pub trait DeliveryPermission: Send + Sync + 'static {
    /// Whether the same session may still read the same stored object. A check
    /// that cannot be completed is a refusal.
    async fn still_allowed(&self) -> bool;
}

/// Content that matched the ledger far enough to start a response.
pub struct Prepared(Content);

enum Content {
    Complete {
        bytes: Vec<u8>,
        held: OwnedSemaphorePermit,
    },
    Chunked {
        chunks: Box<PlaintextChunks>,
        length: u64,
        slot: OwnedSemaphorePermit,
    },
}

/// Plaintext held for one response with its memory permit. The server gets
/// copies, so dropping it frees both even when the server stops asking.
struct HeldPlaintext {
    content: Option<(Vec<u8>, OwnedSemaphorePermit)>,
    taken_at: Instant,
}

impl HeldPlaintext {
    /// A copy of the piece at `from`, or `None` once the content was freed.
    /// Taking the last piece frees it.
    fn take_piece(&mut self, from: usize) -> Option<Bytes> {
        let (bytes, _) = self.content.as_ref()?;
        let end = bytes.len().min(from + HELD_PIECE_BYTES);
        let piece = Bytes::copy_from_slice(&bytes[from..end]);
        if end == bytes.len() {
            self.content = None;
        }
        self.taken_at = Instant::now();
        Some(piece)
    }
}

/// Dropped with a request. Work still running for it then stops.
#[derive(Default)]
struct Abandoned(Arc<AtomicBool>);

impl Drop for Abandoned {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[derive(Default)]
struct KeyState {
    identity: Option<X25519Identity>,
    failed_at: Option<Instant>,
}

struct Inner {
    object_root: PathBuf,
    object_limits: ObjectLimits,
    key_source: KeySource,
    key: Mutex<KeyState>,
    limits: DeliveryLimits,
    decrypt: Arc<Semaphore>,
    memory: Arc<Semaphore>,
    streams: Arc<Semaphore>,
    stopping: watch::Sender<bool>,
}

/// Intentionally not Debug: it holds the service key.
#[derive(Clone)]
pub struct AttachmentDelivery {
    inner: Arc<Inner>,
}

impl AttachmentDelivery {
    /// No file or network access. The object root and the key are opened when
    /// they are first needed, so a missing key only stops attachments.
    pub fn new(object_root: PathBuf, object_limits: ObjectLimits, key_source: KeySource) -> Self {
        Self::with_limits(
            object_root,
            object_limits,
            key_source,
            DeliveryLimits::default(),
        )
    }

    pub fn with_limits(
        object_root: PathBuf,
        object_limits: ObjectLimits,
        key_source: KeySource,
        limits: DeliveryLimits,
    ) -> Self {
        let budget =
            usize::try_from(limits.memory_budget_bytes.div_ceil(MIB)).unwrap_or(usize::MAX);
        Self {
            inner: Arc::new(Inner {
                object_root,
                object_limits,
                key_source,
                key: Mutex::new(KeyState::default()),
                limits,
                decrypt: Arc::new(Semaphore::new(limits.decrypt_slots)),
                memory: Arc::new(Semaphore::new(budget.min(Semaphore::MAX_PERMITS))),
                streams: Arc::new(Semaphore::new(limits.stream_slots)),
                stopping: watch::Sender::new(false),
            }),
        }
    }

    /// End every running download so that the process can stop in time.
    pub fn shut_down(&self) {
        self.inner.stopping.send_replace(true);
    }

    async fn identity(&self) -> Option<X25519Identity> {
        let mut state = self.inner.key.lock().await;
        if let Some(identity) = &state.identity {
            return Some(identity.clone());
        }
        if state
            .failed_at
            .is_some_and(|at| at.elapsed() < self.inner.limits.key_retry)
        {
            return None;
        }
        match self.inner.key_source.load().await {
            Ok(identity) => {
                eprintln!("browser_attachment_key_ready");
                state.identity = Some(identity.clone());
                state.failed_at = None;
                Some(identity)
            }
            Err(error) => {
                eprintln!("{error}");
                state.failed_at = Some(Instant::now());
                None
            }
        }
    }

    /// Load the key at startup, retry while it is missing and keep a secret
    /// store token alive until `shut_down`.
    pub async fn maintain(self) {
        let mut stopping = self.inner.stopping.subscribe();
        let mut renewal_failed = false;
        loop {
            let mut wait = if self.identity().await.is_some() {
                TOKEN_RENEW_MAX
            } else {
                self.inner.limits.key_retry
            };
            if let KeySource::OpenBao(store) = &self.inner.key_source {
                match store.renew_token().await {
                    Ok(seconds) => {
                        renewal_failed = false;
                        wait = wait.min(
                            Duration::from_secs(seconds / 3)
                                .clamp(TOKEN_RENEW_MIN, TOKEN_RENEW_MAX),
                        );
                    }
                    Err(error) => {
                        if !renewal_failed {
                            eprintln!("browser_attachment_token_renewal_failed {error}");
                        }
                        renewal_failed = true;
                        wait = wait.min(TOKEN_RETRY);
                    }
                }
            }
            tokio::select! {
                () = tokio::time::sleep(wait) => {}
                _ = stopping.wait_for(|stop| *stop) => return,
            }
        }
    }

    async fn slot(
        &self,
        slots: &Arc<Semaphore>,
        permits: u32,
    ) -> Result<OwnedSemaphorePermit, DeliveryError> {
        tokio::time::timeout(
            self.inner.limits.slot_wait,
            slots.clone().acquire_many_owned(permits),
        )
        .await
        .map_err(|_| DeliveryError::Busy)?
        .map_err(|_| DeliveryError::Unavailable)
    }

    /// Open the object named by an authorized ledger record.
    pub async fn prepare(
        &self,
        workspace_id: Uuid,
        record: &FileDeliveryRecord,
    ) -> Result<Prepared, DeliveryError> {
        let object_id = Uuid::parse_str(&record.object_ref)
            .ok()
            .filter(|id| id.to_string() == record.object_ref)
            .ok_or(DeliveryError::Unavailable)?;
        let digest = |value: &[u8]| -> Result<[u8; 32], DeliveryError> {
            value.try_into().map_err(|_| DeliveryError::Unavailable)
        };
        let expected = ExpectedObject {
            content_bytes: record.content_bytes,
            content_sha256: digest(&record.checksum)?,
            object_bytes: record.object_bytes,
            object_sha256: digest(&record.object_sha256)?,
        };
        if record.crypto_format != "age-v1"
            || expected.content_bytes > self.inner.object_limits.max_plaintext_bytes
        {
            return Err(DeliveryError::Unavailable);
        }
        let identity = self.identity().await.ok_or(DeliveryError::Unavailable)?;
        let root = self.inner.object_root.clone();
        let object_limits = self.inner.object_limits;
        let open = move || ObjectRoot::open(root, object_limits);

        if expected.content_bytes <= self.inner.limits.memory_max_bytes {
            let units = u32::try_from(expected.content_bytes.div_ceil(MIB).max(1))
                .map_err(|_| DeliveryError::Unavailable)?;
            let held = self.slot(&self.inner.memory, units).await?;
            let decrypting = self.slot(&self.inner.decrypt, 1).await?;
            let max = self.inner.limits.memory_max_bytes;
            let (bytes, held) = tokio::task::spawn_blocking(move || {
                // Both permits stay with the blocking work even when the
                // request is dropped.
                let _decrypting = decrypting;
                let bytes =
                    open()?.read_verified(workspace_id, object_id, &identity, expected, max)?;
                Ok::<_, archive_objects::ObjectStoreError>((bytes, held))
            })
            .await
            .map_err(|_| DeliveryError::Unavailable)?
            .map_err(|_| DeliveryError::Unavailable)?;
            return Ok(Prepared(Content::Complete { bytes, held }));
        }

        let slot = self.slot(&self.inner.streams, 1).await?;
        // A request that goes away, or a stopping process, ends the first pass
        // so that the slot is returned.
        let request = Abandoned::default();
        let abandoned = request.0.clone();
        let stopping = self.inner.stopping.subscribe();
        let (chunks, slot) = tokio::task::spawn_blocking(move || {
            let cancelled = || abandoned.load(Ordering::SeqCst) || *stopping.borrow();
            let chunks = open()?
                .open_verified_unless(workspace_id, object_id, expected, &cancelled)?
                .decrypt(&identity)?;
            Ok::<_, archive_objects::ObjectStoreError>((chunks, slot))
        })
        .await
        .map_err(|_| DeliveryError::Unavailable)?
        .map_err(|_| DeliveryError::Unavailable)?;
        Ok(Prepared(Content::Chunked {
            chunks: Box::new(chunks),
            length: expected.content_bytes,
            slot,
        }))
    }

    /// The response for prepared content. The caller has authorized it again
    /// and recorded the delivery.
    pub fn respond(
        &self,
        record: &FileDeliveryRecord,
        prepared: Prepared,
        permission: impl DeliveryPermission,
    ) -> Response {
        match prepared.0 {
            Content::Complete { bytes, held } => {
                let length = bytes.len();
                let body = held_body(bytes, held, self.inner.limits);
                content_response(record, body, length as u64)
            }
            Content::Chunked {
                chunks,
                length,
                slot,
            } => {
                let (sender, receiver) = mpsc::channel(CHANNEL_CHUNKS);
                let aborted = Arc::new(AtomicBool::new(false));
                tokio::spawn(send_chunks(
                    chunks,
                    sender,
                    aborted.clone(),
                    permission,
                    self.inner.limits,
                    self.inner.stopping.subscribe(),
                    slot,
                ));
                content_response(record, chunked_body(receiver, aborted, length), length)
            }
        }
    }
}

/// The body of content held in memory. The memory permit stays until the
/// server has taken every piece, or until the watcher frees it.
fn held_body(bytes: Vec<u8>, permit: OwnedSemaphorePermit, limits: DeliveryLimits) -> Body {
    let length = bytes.len();
    let held = Arc::new(StateMutex::new(HeldPlaintext {
        content: Some((bytes, permit)),
        taken_at: Instant::now(),
    }));
    let (reading, gone) = oneshot::channel();
    tokio::spawn(free_when_stalled(Arc::downgrade(&held), gone, limits));
    Body::from_stream(futures_util::stream::unfold(
        (held, reading, 0),
        move |(held, reading, sent)| async move {
            if sent >= length {
                return None;
            }
            let piece = held
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take_piece(sent);
            Some(match piece {
                Some(piece) => {
                    let sent = sent + piece.len();
                    (Ok(piece), (held, reading, sent))
                }
                None => (
                    Err(io::Error::other("attachment_delivery_aborted")),
                    (held, reading, length),
                ),
            })
        },
    ))
}

/// The server does not ask a blocked connection for more, so a timer frees
/// content that is read too slowly or not at all.
async fn free_when_stalled(
    held: Weak<StateMutex<HeldPlaintext>>,
    mut gone: oneshot::Receiver<()>,
    limits: DeliveryLimits,
) {
    let end = Instant::now() + limits.held_deadline;
    loop {
        let due = {
            let Some(held) = held.upgrade() else {
                return;
            };
            let mut held = held.lock().unwrap_or_else(PoisonError::into_inner);
            if held.content.is_none() {
                return;
            }
            let due = end.min(held.taken_at + limits.held_idle_timeout);
            if Instant::now() >= due {
                held.content = None;
                return;
            }
            due
        };
        tokio::select! {
            // The body was dropped.
            _ = &mut gone => return,
            () = tokio::time::sleep_until(due) => {}
        }
    }
}

/// Decrypt and hand over one chunk at a time. Any failure marks the download
/// aborted, so the body reports an error instead of ending normally.
async fn send_chunks(
    mut chunks: Box<PlaintextChunks>,
    sender: mpsc::Sender<Bytes>,
    aborted: Arc<AtomicBool>,
    permission: impl DeliveryPermission,
    limits: DeliveryLimits,
    mut stopping: watch::Receiver<bool>,
    _slot: OwnedSemaphorePermit,
) {
    let mut authorized_at = Instant::now();
    let complete = loop {
        let Ok((returned, next)) = tokio::task::spawn_blocking(move || {
            let next = chunks.next_chunk();
            (chunks, next)
        })
        .await
        else {
            break false;
        };
        chunks = returned;
        let Ok(Some(PlaintextChunk { bytes, last })) = next else {
            break false;
        };
        if last || authorized_at.elapsed() >= limits.recheck_interval {
            if !permission.still_allowed().await {
                break false;
            }
            authorized_at = Instant::now();
        }
        let sent = tokio::select! {
            biased;
            _ = stopping.wait_for(|stop| *stop) => false,
            sent = sender.send_timeout(Bytes::from(bytes), limits.send_timeout) => sent.is_ok(),
        };
        if !sent {
            break false;
        }
        if last {
            break true;
        }
    };
    if !complete {
        // Set before the sender is dropped: buffered chunks are not sent
        // either.
        aborted.store(true, Ordering::SeqCst);
    }
}

fn chunked_body(receiver: mpsc::Receiver<Bytes>, aborted: Arc<AtomicBool>, length: u64) -> Body {
    Body::from_stream(futures_util::stream::unfold(
        (receiver, aborted, length),
        |(mut receiver, aborted, remaining)| async move {
            if remaining == 0 {
                return None;
            }
            match receiver.recv().await {
                Some(bytes) if !aborted.load(Ordering::SeqCst) => {
                    let remaining = remaining.saturating_sub(bytes.len() as u64);
                    Some((Ok(bytes), (receiver, aborted, remaining)))
                }
                _ => Some((
                    Err(io::Error::other("attachment_delivery_aborted")),
                    (receiver, aborted, 0),
                )),
            }
        },
    ))
}

/// Only these stored kinds are ever given a type the browser renders.
fn inline_content_type(content_kind: &str) -> Option<&'static str> {
    match content_kind {
        "png" => Some("image/png"),
        "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        _ => None,
    }
}

fn content_response(record: &FileDeliveryRecord, body: Body, length: u64) -> Response {
    // The Slack MIME type is never sent back.
    let inline = match record.metadata.delivery {
        FileDelivery::Inline => inline_content_type(&record.content_kind),
        _ => None,
    };
    let disposition = content_disposition(
        if inline.is_some() {
            "inline"
        } else {
            "attachment"
        },
        &download_name(&record.metadata.name),
    );
    let mut response = Response::new(body);
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(inline.unwrap_or("application/octet-stream")),
    );
    headers.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_str(&disposition).unwrap_or(HeaderValue::from_static("attachment")),
    );
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(length));
    for (name, value) in [
        ("accept-ranges", "none"),
        ("cache-control", "no-store"),
        ("content-security-policy", "default-src 'none'; sandbox"),
        ("cross-origin-resource-policy", "same-origin"),
        ("x-content-type-options", "nosniff"),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    response
}

/// A file name that is safe to offer for saving: no control, direction or
/// zero-width characters, no path separators, at most 200 bytes.
pub fn download_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .filter(|character| {
            !character.is_control()
                && !matches!(
                    character,
                    '/' | '\\'
                        | '\u{061c}'
                        | '\u{200b}'..='\u{200f}'
                        | '\u{2028}'..='\u{202e}'
                        | '\u{2060}'
                        | '\u{2066}'..='\u{2069}'
                        | '\u{feff}'
                )
        })
        .collect();
    let cleaned = cleaned.trim();
    if cleaned.chars().all(|character| character == '.') {
        return FALLBACK_NAME.to_owned();
    }
    if cleaned.len() <= MAX_NAME_BYTES {
        return cleaned.to_owned();
    }
    // Keep a short extension when the name is cut.
    let extension = cleaned
        .rfind('.')
        .map(|at| &cleaned[at..])
        .filter(|extension| extension.len() <= MAX_EXTENSION_BYTES)
        .unwrap_or_default();
    let mut end = MAX_NAME_BYTES - extension.len();
    while !cleaned.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{extension}", &cleaned[..end])
}

/// RFC 6266: an ASCII `filename` for old readers and the UTF-8 `filename*`.
fn content_disposition(kind: &str, name: &str) -> String {
    let ascii: String = name
        .chars()
        .map(|character| {
            if (character.is_ascii_graphic() || character == ' ')
                && !matches!(character, '"' | '%' | ';')
            {
                character
            } else {
                '_'
            }
        })
        .collect();
    let mut encoded = String::with_capacity(name.len());
    for byte in name.bytes() {
        if byte.is_ascii_alphanumeric() || b"!#$&+-.^_`|~".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    format!("{kind}; filename=\"{ascii}\"; filename*=UTF-8''{encoded}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::attachment_key::tests::{private_directory, private_file};
    use archive_core::FileMetadata;
    use archive_objects::RecipientPair;
    use http_body_util::BodyExt;
    use std::{
        fs,
        io::{Read, Seek, SeekFrom, Write},
        os::unix::fs::DirBuilderExt,
        sync::atomic::AtomicUsize,
    };

    const CHUNK: usize = archive_objects::STREAM_CHUNK_BYTES;

    struct Fixture {
        directory: PathBuf,
        root: PathBuf,
        identity_file: PathBuf,
        identity_text: String,
        identity: X25519Identity,
        workspace: Uuid,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.directory);
        }
    }

    impl Fixture {
        fn new() -> Self {
            use age::secrecy::ExposeSecret;
            let directory = private_directory();
            let root = directory.join("objects");
            fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
            let identity = X25519Identity::generate();
            let identity_text = format!("{}\n", identity.to_string().expose_secret());
            let identity_file = private_file(&directory, "identity", &identity_text);
            Self {
                directory,
                root,
                identity_file,
                identity_text,
                identity,
                workspace: Uuid::new_v4(),
            }
        }

        fn delivery(&self, limits: DeliveryLimits) -> AttachmentDelivery {
            AttachmentDelivery::with_limits(
                self.root.clone(),
                ObjectLimits::default(),
                KeySource::IdentityFile(self.identity_file.clone()),
                limits,
            )
        }

        /// Seal content and describe it as the released ledger row would.
        fn record(&self, content: &[u8], name: &str, mime: &str) -> FileDeliveryRecord {
            let object = Uuid::new_v4();
            let recovery = X25519Identity::generate().to_public();
            let sealed = ObjectRoot::open(&self.root, ObjectLimits::default())
                .unwrap()
                .seal(
                    self.workspace,
                    object,
                    &RecipientPair::new(self.identity.to_public(), recovery).unwrap(),
                    &mut &content[..],
                )
                .unwrap();
            let kind = sealed.content_kind.as_str().to_owned();
            FileDeliveryRecord {
                metadata: FileMetadata {
                    id: Uuid::new_v4(),
                    name: name.to_owned(),
                    mime_type: Some(mime.to_owned()),
                    size: Some(content.len() as i64),
                    state: "ready".to_owned(),
                    delivery: FileDelivery::for_stored(&kind, Some(mime), sealed.content_bytes),
                    unavailable_reason: None,
                },
                object_ref: object.to_string(),
                checksum: sealed.content_sha256.to_vec(),
                crypto_format: "age-v1".to_owned(),
                key_version: "synthetic-v1".to_owned(),
                content_bytes: sealed.content_bytes,
                content_kind: kind,
                object_bytes: sealed.object_bytes,
                object_sha256: sealed.object_sha256.to_vec(),
            }
        }

        fn object_path(&self, record: &FileDeliveryRecord) -> PathBuf {
            ObjectRoot::open(&self.root, ObjectLimits::default())
                .unwrap()
                .object_path(self.workspace, record.object_ref.parse().unwrap())
        }

        fn corrupt(&self, record: &FileDeliveryRecord) {
            let path = self.object_path(record);
            let mut file = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(path)
                .unwrap();
            file.seek(SeekFrom::End(-1)).unwrap();
            let mut byte = [0_u8];
            file.read_exact(&mut byte).unwrap();
            file.seek(SeekFrom::End(-1)).unwrap();
            file.write_all(&[byte[0] ^ 1]).unwrap();
        }
    }

    /// Allows a fixed number of checks.
    #[derive(Clone)]
    struct Allow(Arc<AtomicUsize>);

    impl Allow {
        fn times(count: usize) -> Self {
            Self(Arc::new(AtomicUsize::new(count)))
        }
        fn always() -> Self {
            Self::times(usize::MAX)
        }
    }

    #[async_trait]
    impl DeliveryPermission for Allow {
        async fn still_allowed(&self) -> bool {
            self.0
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                    left.checked_sub(1)
                })
                .is_ok()
        }
    }

    fn content(length: usize) -> Vec<u8> {
        (0..length).map(|index| (index * 31 % 251) as u8).collect()
    }

    fn streaming() -> DeliveryLimits {
        DeliveryLimits {
            memory_max_bytes: 0,
            slot_wait: Duration::from_millis(100),
            ..DeliveryLimits::default()
        }
    }

    /// The bytes received and whether the body ended normally.
    async fn drain(body: Body) -> (Vec<u8>, bool) {
        let mut body = body;
        let mut received = Vec::new();
        loop {
            match tokio::time::timeout(Duration::from_secs(20), body.frame())
                .await
                .expect("the body must make progress")
            {
                Some(Ok(frame)) => {
                    received.extend_from_slice(&frame.into_data().unwrap_or_default())
                }
                Some(Err(_)) => return (received, false),
                None => return (received, true),
            }
        }
    }

    async fn serve(
        delivery: &AttachmentDelivery,
        fixture: &Fixture,
        record: &FileDeliveryRecord,
        permission: Allow,
    ) -> Response {
        let prepared = delivery
            .prepare(fixture.workspace, record)
            .await
            .map_err(|error| format!("{error:?}"))
            .unwrap();
        delivery.respond(record, prepared, permission)
    }

    fn header_of<'a>(response: &'a Response, name: &str) -> &'a str {
        response.headers()[name].to_str().unwrap()
    }

    #[tokio::test]
    async fn small_content_is_verified_whole_and_holds_memory_until_taken() {
        let fixture = Fixture::new();
        let delivery = fixture.delivery(DeliveryLimits::default());
        let mut image = b"\x89PNG\r\n\x1a\n".to_vec();
        image.extend(content(3 * MIB as usize));
        let record = fixture.record(&image, "synthetic 図.png", "image/png");
        let free = delivery.inner.memory.available_permits();
        let response = serve(&delivery, &fixture, &record, Allow::times(0)).await;
        assert_eq!(delivery.inner.memory.available_permits(), free - 4);
        assert_eq!(header_of(&response, "content-type"), "image/png");
        assert_eq!(
            header_of(&response, "content-disposition"),
            "inline; filename=\"synthetic _.png\"; filename*=UTF-8''synthetic%20%E5%9B%B3.png"
        );
        assert_eq!(
            header_of(&response, "content-length"),
            image.len().to_string()
        );
        assert_eq!(
            header_of(&response, "content-security-policy"),
            "default-src 'none'; sandbox"
        );
        assert_eq!(
            header_of(&response, "cross-origin-resource-policy"),
            "same-origin"
        );
        assert_eq!(header_of(&response, "cache-control"), "no-store");
        assert_eq!(header_of(&response, "x-content-type-options"), "nosniff");
        let (bytes, complete) = drain(response.into_body()).await;
        assert!(complete && bytes == image);
        assert_eq!(delivery.inner.memory.available_permits(), free);
        // Memory that stays in use refuses the next one.
        let small = fixture.delivery(DeliveryLimits {
            memory_budget_bytes: 4 * MIB,
            slot_wait: Duration::from_millis(100),
            ..DeliveryLimits::default()
        });
        let held = serve(&small, &fixture, &record, Allow::times(0)).await;
        assert_eq!(
            small.prepare(fixture.workspace, &record).await.err(),
            Some(DeliveryError::Busy)
        );
        drop(held);
        assert!(small.prepare(fixture.workspace, &record).await.is_ok());
    }

    #[tokio::test]
    async fn held_content_read_too_slowly_gives_its_memory_back() {
        let fixture = Fixture::new();
        let bytes = content(3 * MIB as usize);
        let record = fixture.record(&bytes, "synthetic.bin", "text/plain");
        let limits = DeliveryLimits {
            memory_budget_bytes: 4 * MIB,
            slot_wait: Duration::from_millis(100),
            held_idle_timeout: Duration::from_millis(400),
            ..DeliveryLimits::default()
        };
        let delivery = fixture.delivery(limits);
        // Nothing read, then one piece read: both are ended while idle.
        for read_first in [false, true] {
            let stalled = serve(&delivery, &fixture, &record, Allow::times(0)).await;
            let mut stalled = stalled.into_body();
            if read_first {
                stalled.frame().await.unwrap().unwrap();
            }
            assert_eq!(
                delivery.prepare(fixture.workspace, &record).await.err(),
                Some(DeliveryError::Busy)
            );
            tokio::time::sleep(Duration::from_millis(600)).await;
            assert_eq!(delivery.inner.memory.available_permits(), 4);
            let (received, complete) = drain(stalled).await;
            assert!(!complete && received.is_empty());
        }
        // A reader that keeps taking pieces is not cut, however long it takes.
        let response = serve(&delivery, &fixture, &record, Allow::times(0)).await;
        let mut stream = response.into_body();
        let mut received = Vec::new();
        while let Some(frame) = stream.frame().await {
            received.extend_from_slice(&frame.unwrap().into_data().unwrap());
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(received == bytes);
        // The deadline ends a trickle that never goes idle.
        let delivery = fixture.delivery(DeliveryLimits {
            held_deadline: Duration::from_millis(300),
            ..limits
        });
        let mut stream = serve(&delivery, &fixture, &record, Allow::times(0))
            .await
            .into_body();
        let mut ended = false;
        for _ in 0..100 {
            match stream.frame().await {
                Some(Ok(_)) => tokio::time::sleep(Duration::from_millis(40)).await,
                Some(Err(_)) => {
                    ended = true;
                    break;
                }
                None => break,
            }
        }
        assert!(ended);
        assert_eq!(delivery.inner.memory.available_permits(), 4);
    }

    #[tokio::test]
    async fn content_that_only_claims_to_be_an_image_is_a_download() {
        let fixture = Fixture::new();
        let delivery = fixture.delivery(DeliveryLimits::default());
        for (bytes, mime) in [
            (
                b"<html><script>synthetic</script></html>".as_slice(),
                "image/png",
            ),
            (
                b"<svg xmlns='http://www.w3.org/2000/svg'/>",
                "image/svg+xml",
            ),
            (b"\x89PNG\r\n\x1a\nsynthetic", "text/html"),
            (b"", "image/png"),
        ] {
            let record = fixture.record(bytes, "synthetic.png", mime);
            let response = serve(&delivery, &fixture, &record, Allow::times(0)).await;
            assert_eq!(
                header_of(&response, "content-type"),
                "application/octet-stream"
            );
            assert!(header_of(&response, "content-disposition").starts_with("attachment; "));
            let (received, complete) = drain(response.into_body()).await;
            assert!(complete && received == bytes);
        }
    }

    #[tokio::test]
    async fn large_content_is_streamed_whole() {
        let fixture = Fixture::new();
        let delivery = fixture.delivery(streaming());
        for length in [1, CHUNK, CHUNK + 1, 9 * CHUNK, 3 * MIB as usize + 17] {
            let bytes = content(length);
            let record = fixture.record(&bytes, "synthetic.bin", "application/zip");
            let response = serve(&delivery, &fixture, &record, Allow::always()).await;
            assert_eq!(header_of(&response, "content-length"), length.to_string());
            assert!(header_of(&response, "content-disposition").starts_with("attachment; "));
            let (received, complete) = drain(response.into_body()).await;
            assert!(complete, "{length}");
            assert!(received == bytes, "{length}");
        }
    }

    #[tokio::test]
    async fn damaged_ciphertext_never_starts_a_response() {
        let fixture = Fixture::new();
        for limits in [DeliveryLimits::default(), streaming()] {
            let delivery = fixture.delivery(limits);
            let record = fixture.record(&content(4 * CHUNK), "synthetic.bin", "text/plain");
            fixture.corrupt(&record);
            assert_eq!(
                delivery.prepare(fixture.workspace, &record).await.err(),
                Some(DeliveryError::Unavailable)
            );
            let missing = fixture.record(b"synthetic", "synthetic.bin", "text/plain");
            fs::remove_file(fixture.object_path(&missing)).unwrap();
            assert_eq!(
                delivery.prepare(fixture.workspace, &missing).await.err(),
                Some(DeliveryError::Unavailable)
            );
        }
    }

    #[tokio::test]
    async fn a_plaintext_mismatch_ends_the_stream_before_the_last_chunk() {
        let fixture = Fixture::new();
        let bytes = content(6 * CHUNK + 5);
        let mut record = fixture.record(&bytes, "synthetic.bin", "text/plain");
        record.checksum = vec![7; 32];
        let delivery = fixture.delivery(streaming());
        let response = serve(&delivery, &fixture, &record, Allow::always()).await;
        let (received, complete) = drain(response.into_body()).await;
        assert!(!complete);
        assert!(received.len() <= 6 * CHUNK);
        // Held in memory, the same mismatch returns nothing at all.
        let whole = fixture.delivery(DeliveryLimits::default());
        assert!(whole.prepare(fixture.workspace, &record).await.is_err());
    }

    #[tokio::test]
    async fn revoked_permission_ends_a_download() {
        let fixture = Fixture::new();
        let bytes = content(40 * CHUNK);
        let record = fixture.record(&bytes, "synthetic.bin", "text/plain");
        // Every chunk asks again: allow ten of them.
        let delivery = fixture.delivery(DeliveryLimits {
            recheck_interval: Duration::ZERO,
            ..streaming()
        });
        let response = serve(&delivery, &fixture, &record, Allow::times(10)).await;
        let (received, complete) = drain(response.into_body()).await;
        assert!(!complete);
        assert!(received.len() <= 10 * CHUNK);
        // Without an interval due, the last chunk still asks.
        let delivery = fixture.delivery(streaming());
        let response = serve(&delivery, &fixture, &record, Allow::times(0)).await;
        let (received, complete) = drain(response.into_body()).await;
        assert!(!complete);
        assert!(received.len() < bytes.len());
    }

    #[tokio::test]
    async fn stream_slots_are_bounded_and_returned_when_a_reader_stalls_or_leaves() {
        let fixture = Fixture::new();
        let record = fixture.record(&content(40 * CHUNK), "synthetic.bin", "text/plain");
        let delivery = fixture.delivery(DeliveryLimits {
            stream_slots: 1,
            send_timeout: Duration::from_millis(600),
            ..streaming()
        });
        let stalled = serve(&delivery, &fixture, &record, Allow::always()).await;
        assert_eq!(
            delivery.prepare(fixture.workspace, &record).await.err(),
            Some(DeliveryError::Busy)
        );
        // Nothing is read: the download is ended and its slot returned.
        tokio::time::sleep(Duration::from_millis(900)).await;
        assert_eq!(delivery.inner.streams.available_permits(), 1);
        let (received, complete) = drain(stalled.into_body()).await;
        assert!(!complete);
        assert!(received.is_empty(), "buffered chunks are not sent either");
        // A reader that goes away returns its slot too.
        let left = serve(&delivery, &fixture, &record, Allow::always()).await;
        assert_eq!(delivery.inner.streams.available_permits(), 0);
        drop(left);
        tokio::time::timeout(Duration::from_secs(5), delivery.inner.streams.acquire())
            .await
            .unwrap()
            .unwrap()
            .forget();
    }

    #[tokio::test]
    async fn shutting_down_ends_running_downloads() {
        let fixture = Fixture::new();
        let record = fixture.record(&content(40 * CHUNK), "synthetic.bin", "text/plain");
        let delivery = fixture.delivery(streaming());
        let response = serve(&delivery, &fixture, &record, Allow::always()).await;
        delivery.shut_down();
        let (received, complete) = drain(response.into_body()).await;
        assert!(!complete);
        assert!(received.len() < 40 * CHUNK);
        // A first pass over a large file stops too, and returns its slot.
        assert_eq!(
            delivery.prepare(fixture.workspace, &record).await.err(),
            Some(DeliveryError::Unavailable)
        );
        assert_eq!(
            delivery.inner.streams.available_permits(),
            DeliveryLimits::default().stream_slots
        );
        tokio::time::timeout(Duration::from_secs(5), delivery.clone().maintain())
            .await
            .expect("maintenance ends after shut_down");
    }

    #[tokio::test]
    async fn a_missing_key_stops_only_delivery_and_is_read_again_later() {
        let fixture = Fixture::new();
        let record = fixture.record(b"synthetic", "synthetic.bin", "text/plain");
        let delivery = fixture.delivery(DeliveryLimits {
            key_retry: Duration::from_millis(500),
            ..DeliveryLimits::default()
        });
        fs::remove_file(&fixture.identity_file).unwrap();
        let unavailable = Some(DeliveryError::Unavailable);
        assert_eq!(
            delivery.prepare(fixture.workspace, &record).await.err(),
            unavailable
        );
        private_file(&fixture.directory, "identity", &fixture.identity_text);
        assert_eq!(
            delivery.prepare(fixture.workspace, &record).await.err(),
            unavailable,
            "not read again at once"
        );
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert!(delivery.prepare(fixture.workspace, &record).await.is_ok());
    }

    #[test]
    fn download_names_cannot_carry_paths_controls_or_direction_marks() {
        assert_eq!(download_name("synthetic.pdf"), "synthetic.pdf");
        assert_eq!(download_name("合成 の資料.pdf"), "合成 の資料.pdf");
        assert_eq!(download_name("../../etc/passwd"), "....etcpasswd");
        assert_eq!(download_name("a\\b/c\r\nd\u{0}\u{7f}\u{85}e"), "abcde");
        assert_eq!(
            download_name("safe\u{202e}fdp.exe\u{2066}\u{200f}"),
            "safefdp.exe"
        );
        assert_eq!(
            download_name("a\u{200b}b\u{200c}c\u{200d}d\u{2060}e\u{feff}.txt"),
            "abcde.txt"
        );
        for empty in ["", "   ", ".", "..", "//", "\u{202e}"] {
            assert_eq!(download_name(empty), FALLBACK_NAME, "{empty:?}");
        }
        let long = format!("{}.pdf", "あ".repeat(100));
        let cut = download_name(&long);
        assert!(
            cut.len() <= MAX_NAME_BYTES && cut.ends_with("あ.pdf"),
            "{cut}"
        );
        let no_extension = download_name(&format!("a.{}", "b".repeat(300)));
        assert_eq!(no_extension.len(), MAX_NAME_BYTES);
        assert_eq!(
            content_disposition("attachment", "a\"; filename=x%.txt"),
            "attachment; filename=\"a__ filename=x_.txt\"; \
             filename*=UTF-8''a%22%3B%20filename%3Dx%25.txt"
        );
    }
}
