//! Domain types and deterministic development fixtures for SlackLogger.
//!
//! The core crate deliberately has no database, HTTP, Slack SDK, or filesystem
//! dependency.  Adapters can depend on these types while the same validation
//! rules are exercised by the synthetic tests.

mod conversion;
pub mod directory;
mod embedding;
mod error;
pub mod fixtures;
mod import;
pub mod membership;
pub mod mentions;
mod model;
pub mod public_collection;
pub mod slack_budget;
mod timestamp;

// Re-exported so source/adapters can name the shared wall-clock type in their
// signatures without adding a direct chrono dependency (Cargo.lock unchanged).
pub use chrono;

pub use conversion::{
    ImportConversionHold, ImportConversionMetadata, ImportConversionOrigin, ImportConversionRow,
};
pub use embedding::{
    EmbeddingChunk, EmbeddingKind, EmbeddingProvider, FakeEmbeddingProvider, ModelSpec,
    validate_embedding, validate_embedding_for_spec,
};
pub use error::ArchiveError;
pub use fixtures::{
    FakeSlackSource, SYNTHETIC_FIXTURE_ID, SyntheticFixture, parse_synthetic_fixture,
    synthetic_fixture, synthetic_fixture_events,
};
pub use import::{
    IMPORT_HOLD_REASON_CODES, ImportHeldRecord, ImportPageMetadata, ImportScope, ImportScopeLink,
    ImportSourcePageState, ImportUnresolvedAttachment,
};
pub use model::{
    ApplyOutcome, ArchiveStatus, AttachmentLineage, AuthContext, Author, Change, Channel,
    FileDelivery, FileInput, FileMetadata, INLINE_IMAGE_MAX_BYTES, IngestEvent, IngestPage,
    IngestReport, MAX_IDENTIFIER_CHARS, MAX_INGEST_PAGE_EVENTS, MAX_PAGE_LIMIT, MAX_QUERY_CHARS,
    MAX_SEARCH_LIMIT, MAX_TEXT_CHARS, Message, MessageBody, MessagePage, MessageReactions,
    MessageSource, MessageWindow, Page, PageRequest, Principal, RECENT_BOUNDARY_DAYS, Reaction,
    SearchHit, SearchMode, SearchRequest, SearchResponse, SourceKey, SourceKind, StoredMessage,
    ThreadInfo, ThreadResponse, UnresolvedFileInput, UnresolvedFileMetadata, UnresolvedFileReason,
    UserNames, format_utc_micros, normalize_display_name, normalize_file_name,
    normalize_identifier, normalize_message_text, normalize_mime_type, normalize_slack_id,
    normalize_text, parse_utc_micros, recent_boundary,
};
pub use timestamp::SlackTs;
