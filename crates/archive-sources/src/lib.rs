//! Slack export parsing, bounded offline imports, and source transports.
//!
//! Parsers and offline conversion stop at typed [`archive_core::IngestEvent`]
//! values and a store transaction boundary; they never open files or fetch URLs.
//! The explicit Slack HTTP adapter is separate and never downloads attachments.

pub mod avatar;
mod collector;
pub mod directory;
pub mod directory_transport;
mod legacy_conversion;
mod legacy_import;
pub use legacy_import::{PreparedLegacyImport, prepare_legacy_import, prepare_xlsx_import};
mod offline;
mod parser;
mod preflight;
pub mod public_discovery;
mod revisit;
mod slack_api;
mod slack_http;
mod transport;
mod xlsx;

pub use collector::{
    AdvanceDecision, BlockedReason, COLLECTOR_STATE_VERSION, CollectorConfig, CollectorCycleGate,
    CollectorCyclePermit, CollectorCycleResult, CollectorError, CollectorExecutionError,
    CollectorFence, CollectorPersistenceError, CollectorPlan, CollectorRunError, CollectorState,
    CollectorStateStore, CollectorTarget, CollectorWindowExecutor,
    DEFAULT_COLLECTOR_INTERVAL_MICROS, DEFAULT_COLLECTOR_OVERLAP_MICROS,
    MAX_COLLECTOR_INTERVAL_MICROS, PUBLIC_COLLECTOR_INTERVAL_MICROS, PUBLIC_REVISIT_PERIOD_MICROS,
    PendingWindow, WindowCompletion, run_backfill_cycle, run_collector_cycle,
    run_observation_cycle, run_scheduled_observation_cycle,
};
pub use legacy_conversion::{
    LEGACY_CONVERTER_REVISION, LegacyAttachmentMapping, LegacyAuthorColumn, LegacyAuthorKind,
    LegacyCell, LegacyColumnMap, LegacyConversionBatch, LegacyConversionError,
    LegacyConversionReport, LegacyDecodedRow, LegacyField, LegacyFileColumns, LegacyHeldRow,
    LegacyHoldCategory, LegacyHoldReason, LegacyOriginalSource, LegacyRowLineage,
    LegacyUnusableCell, MAX_LEGACY_COLUMNS, MAX_LEGACY_DECODED_BYTES, MAX_LEGACY_ROWS,
    convert_legacy_rows,
};
pub use offline::{
    DEFAULT_OFFLINE_INPUT_BYTES, MAX_OFFLINE_INPUT_BYTES, OfflineImportIdentity,
    OfflineImportOptions, OfflineImportReport, offline_import_identity, run_offline_import,
};
pub use parser::{
    DEFAULT_PARSER_REVISION, DELETED_PARENT_SUBTYPE, HeldRecord, HoldReason, ImportBatch,
    ImportCoverage, ImportMapping, ImportParser, ImportProvenance, ImportReport,
    PUBLIC_COLLECTOR_PARSER_REVISION, PUBLIC_COLLECTOR_PARSER_REVISION_V6,
    PUBLIC_COLLECTOR_PARSER_REVISION_V7, PUBLIC_COLLECTOR_PARSER_REVISION_V8,
    PUBLIC_IMPORT_PARSER_REVISION, ThreadActivity, history_thread_activity, history_thread_parents,
    page_reactions,
};
pub use preflight::{OfflineImportPreflightReport, preflight_offline_import};
pub use revisit::{ChangedRecords, changed_records_page, page_message_timestamps, page_ts_bounds};
pub use slack_api::{
    APPROVED_CHANNEL_ID, APPROVED_WORKSPACE_SLUG, PrivateChannelAdmission, SLACK_API_BASE_URL,
    SLACK_DEFAULT_PAGE_LIMIT, SLACK_MAX_RESPONSE_BYTES, SlackApiConfig, SlackAuthIdentity,
    SlackConfigError, SlackConversationInfo, SlackHttpClient, SlackProbeResult, SlackToken,
    SlackWebApiSource,
};
pub use transport::{
    DEFAULT_SOURCE_PAGE_LIMIT, ImportCommitOutcome, ImportRunError, ImportRunOptions,
    ImportRunReport, ImportSleeper, ImportStore, MAX_HISTORY_PAGE_LIMIT, MAX_REPLIES_PAGE_LIMIT,
    MockImportStore, MockReply, MockSlackSource, MockSleeper, SlackSource, SourceError, SourcePage,
    SourceRequest, SourceRequestKind, StoreError, TokioSleeper, run_import,
    run_import_with_sleeper,
};
pub use xlsx::{
    XlsxConversion, XlsxDecoded, XlsxError, XlsxRowOrigin, XlsxSelection, convert_xlsx, decode_xlsx,
};
pub mod membership;
