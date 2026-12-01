//! Synthetic-only importer boundary tests. The existing mock records atomic
//! calls; it does not implement database inbox deduplication, message version
//! ordering, sticky tombstones, or import-audit uniqueness. Those outcomes
//! require separate dedicated PostgreSQL verification after source freeze.

use std::collections::BTreeMap;

use archive_core::{
    ArchiveError, Change, ImportPageMetadata, ImportScope, ImportScopeLink, ImportSourcePageState,
    IngestPage, IngestReport, MAX_INGEST_PAGE_EVENTS, SourceKind,
};
use archive_sources::{
    DEFAULT_OFFLINE_INPUT_BYTES, HoldReason, ImportCommitOutcome, ImportMapping, ImportParser,
    ImportProvenance, ImportRunError, ImportStore, MAX_OFFLINE_INPUT_BYTES, MockImportStore,
    OfflineImportOptions, SourceError, StoreError, offline_import_identity, run_offline_import,
};
use async_trait::async_trait;
use sha2::{Digest, Sha256};
use uuid::Uuid;

const DAILY: &[u8] = include_bytes!("../../../tests/fixtures/offline/daily_messages.json");
const REFORMATTED: &[u8] =
    include_bytes!("../../../tests/fixtures/offline/daily_messages_reformatted.json");
const API: &[u8] = include_bytes!("../../../tests/fixtures/offline/api_envelope.json");
const MIXED: &[u8] = include_bytes!("../../../tests/fixtures/offline/mixed_held.json");
const ALL_HELD: &[u8] = include_bytes!("../../../tests/fixtures/offline/all_held.json");
const MALFORMED: &[u8] = include_bytes!("../../../tests/fixtures/offline/malformed.json");
const UNSUPPORTED: &[u8] = include_bytes!("../../../tests/fixtures/offline/unsupported_shape.json");
const NOT_OK: &[u8] = include_bytes!("../../../tests/fixtures/offline/api_not_ok.json");
const EMPTY: &[u8] = include_bytes!("../../../tests/fixtures/offline/empty.json");
const SNAPSHOTS: &[u8] = include_bytes!("../../../tests/fixtures/offline/snapshot_order.json");
const TOO_MANY: &[u8] = include_bytes!("../../../tests/fixtures/offline/too_many_records.json");
const PRIOR_CURSOR: &str = "synthetic-prior-cursor";

#[tokio::test]
async fn unresolved_body_commit_exposes_both_counters_without_complete_claim() {
    let input = br#"[{"user":"U_SYN","text":"SYNTHETIC_PRIVATE_BODY","ts":"1700000000.000001","files":[{"id":"F_SYN"}]}]"#;
    let mut store = ProbeStore::default();
    let report = run_offline_import(
        input,
        &mut store,
        &ImportParser::default(),
        &mapping(),
        provenance(SourceKind::Import),
        OfflineImportOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(report.events_emitted, 1);
    assert_eq!(report.records_held, 0);
    assert_eq!(report.records_with_unresolved_attachments, 1);
    assert_eq!(report.attachments_unresolved, 1);
    assert!(report.partial && !report.complete);
    assert_eq!(store.attempts[0].metadata.attachments_unresolved, 1);
    assert!(
        !serde_json::to_string(&report)
            .unwrap()
            .contains("SYNTHETIC_PRIVATE_BODY")
    );
}

fn mapping() -> ImportMapping {
    ImportMapping::single(
        Uuid::from_u128(0x11111111_1111_4111_8111_111111111111),
        Uuid::from_u128(0x22222222_2222_4222_8222_222222222222),
        "T_SYN_OFFLINE",
        "C_SYN_OFFLINE",
    )
    .unwrap()
}

fn provenance(kind: SourceKind) -> ImportProvenance {
    ImportProvenance::new(
        "synthetic/private/source-label.json",
        "2026-10-02T00:00:00Z",
        kind,
    )
    .unwrap()
}

fn original_sha(input: &[u8]) -> String {
    format!("{:x}", Sha256::digest(input))
}

fn event_id(input: &[u8], ordinal: usize) -> String {
    format!("offline:{}:{ordinal:08}", original_sha(input))
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct CommitCall {
    page: IngestPage,
    metadata: ImportPageMetadata,
    scope: ImportScope,
    state: ImportSourcePageState,
    link: Option<ImportScopeLink>,
}

/// Adds a one-shot failure gate and call capture around the existing mock.
/// Optional outcomes test summary propagation only, not persistence semantics.
#[derive(Default)]
struct ProbeStore {
    inner: MockImportStore,
    attempts: Vec<CommitCall>,
    fail_next: bool,
    outcome: Option<ImportCommitOutcome>,
    cursor_expiry_calls: usize,
}

#[async_trait]
impl ImportStore for ProbeStore {
    async fn commit_page(
        &mut self,
        page: IngestPage,
        metadata: ImportPageMetadata,
        scope: ImportScope,
        state: ImportSourcePageState,
        link: Option<ImportScopeLink>,
    ) -> Result<ImportCommitOutcome, StoreError> {
        self.attempts.push(CommitCall {
            page: page.clone(),
            metadata: metadata.clone(),
            scope: scope.clone(),
            state: state.clone(),
            link: link.clone(),
        });
        if self.fail_next {
            self.fail_next = false;
            return Err(StoreError::TransactionFailed);
        }
        let outcome = self
            .inner
            .commit_page(page, metadata, scope, state, link)
            .await?;
        Ok(self.outcome.clone().unwrap_or(outcome))
    }

    async fn mark_cursor_expired(
        &mut self,
        _workspace_id: Uuid,
        _channel_id: Uuid,
        _checkpoint_key: &str,
    ) -> Result<(), StoreError> {
        self.cursor_expiry_calls += 1;
        Err(StoreError::TransactionFailed)
    }
}

async fn seeded_store() -> ProbeStore {
    let mapping = mapping();
    let batch = ImportParser::default()
        .parse(
            DAILY,
            &mapping,
            SourceKind::Import,
            provenance(SourceKind::Import),
        )
        .unwrap();
    let metadata = batch.metadata(&mapping).unwrap();
    let scope = ImportScope::legacy(
        "synthetic-prior-scope",
        mapping.team_id.clone(),
        mapping.slack_channel_id.clone(),
    )
    .unwrap();
    let mut store = ProbeStore::default();
    store
        .inner
        .commit_page(
            IngestPage {
                workspace_id: mapping.workspace_id,
                channel_id: mapping.channel_id,
                checkpoint_key: scope.scope_key.clone(),
                next_cursor: Some(PRIOR_CURSOR.to_owned()),
                events: batch.events,
            },
            metadata,
            scope,
            ImportSourcePageState {
                enumeration_complete: false,
                source_limited: false,
                source_cursor: None,
                thread_parents: None,
                reactions: Vec::new(),
            },
            None,
        )
        .await
        .unwrap();
    store
}

fn assert_seed_unchanged(store: &ProbeStore) {
    assert!(store.attempts.is_empty());
    assert_eq!(store.inner.committed_pages().len(), 1);
    assert_eq!(store.inner.checkpoint(), Some(PRIOR_CURSOR));
    assert!(!store.inner.checkpoint_is_complete());
    assert_eq!(store.cursor_expiry_calls, 0);
}

#[tokio::test]
async fn daily_original_bytes_are_one_atomic_page_at_exact_configured_limits() {
    let mut store = ProbeStore::default();
    let mapping = mapping();
    let report = run_offline_import(
        DAILY,
        &mut store,
        &ImportParser::default(),
        &mapping,
        provenance(SourceKind::Import),
        OfflineImportOptions {
            max_input_bytes: DAILY.len(),
            max_records: 3,
        },
    )
    .await
    .unwrap();

    assert_eq!(report.input_bytes, DAILY.len() as u64);
    assert_eq!(report.pages_committed, 1);
    assert_eq!(report.records_seen, 3);
    assert_eq!(report.events_emitted, 3);
    assert_eq!(report.records_held, 0);
    assert!(report.held_by_reason.is_empty());
    assert!(report.complete);
    assert!(!report.partial);
    assert_eq!(report.identity.source_file_sha256, original_sha(DAILY));
    assert_eq!(store.attempts.len(), 1);
    let call = &store.attempts[0];
    call.page.validate().unwrap();
    call.metadata.validate().unwrap();
    call.scope.validate().unwrap();
    assert_eq!(call.page.workspace_id, mapping.workspace_id);
    assert_eq!(call.page.channel_id, mapping.channel_id);
    assert_eq!(call.page.checkpoint_key, report.identity.checkpoint_key);
    assert_eq!(call.scope.scope_key, report.identity.checkpoint_key);
    assert_eq!(call.scope.team_id, mapping.team_id);
    assert_eq!(call.scope.source_channel_id, mapping.slack_channel_id);
    assert_eq!(call.scope.request_kind, "offline_file");
    assert!(call.scope.oldest.is_none());
    assert!(call.scope.latest.is_none());
    assert!(call.scope.root_ts.is_none());
    assert!(call.page.next_cursor.is_none());
    assert!(call.state.source_cursor.is_none());
    assert!(call.state.enumeration_complete);
    assert!(!call.state.source_limited);
    assert!(call.link.is_none());
    assert_eq!(call.metadata.source_file_sha256, original_sha(DAILY));
    assert_eq!(
        call.metadata.event_ids,
        (0..3)
            .map(|index| event_id(DAILY, index))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        call.page
            .events
            .iter()
            .map(|event| event.event_id.clone())
            .collect::<Vec<_>>(),
        call.metadata.event_ids
    );
    assert!(call.page.events.iter().all(|event| {
        event.source.team_id == mapping.team_id
            && event.source.channel_id == mapping.slack_channel_id
    }));
    let Change::Upsert { files, .. } = &call.page.events[2].change else {
        panic!("synthetic bot record is an upsert");
    };
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].slack_file_id, "F_SYN_OFFLINE");
    assert_eq!(files[0].size, Some(42));
    assert!(
        !serde_json::to_string(&call.page)
            .unwrap()
            .contains("url_private")
    );
    assert!(store.inner.checkpoint_is_complete());
    assert_eq!(store.cursor_expiry_calls, 0);
}

#[tokio::test]
async fn validated_api_envelope_retains_exact_envelope_hash_and_record_ordinals() {
    let mut store = ProbeStore::default();
    let report = run_offline_import(
        API,
        &mut store,
        &ImportParser::default(),
        &mapping(),
        provenance(SourceKind::History),
        OfflineImportOptions::default(),
    )
    .await
    .unwrap();
    assert!(report.complete);
    assert_eq!(report.records_seen, 2);
    assert_eq!(report.identity.source_kind, SourceKind::History);
    assert_eq!(report.identity.source_file_sha256, original_sha(API));
    assert_eq!(store.attempts.len(), 1);
    assert_eq!(
        store.attempts[0].metadata.event_ids,
        vec![event_id(API, 0), event_id(API, 1)]
    );
    assert!(
        store.attempts[0]
            .page
            .events
            .iter()
            .all(|event| event.source_kind == SourceKind::History)
    );
}

#[tokio::test]
async fn replay_keeps_event_and_checkpoint_ids_when_observation_and_label_change() {
    let mut store = ProbeStore::default();
    let parser = ImportParser::default();
    let mapping = mapping();
    let first = run_offline_import(
        DAILY,
        &mut store,
        &parser,
        &mapping,
        provenance(SourceKind::Import),
        OfflineImportOptions::default(),
    )
    .await
    .unwrap();
    let replay = run_offline_import(
        DAILY,
        &mut store,
        &parser,
        &mapping,
        ImportProvenance::new(
            "another-synthetic-label",
            "2099-01-01T00:00:00Z",
            SourceKind::Import,
        )
        .unwrap(),
        OfflineImportOptions {
            max_input_bytes: DAILY.len(),
            max_records: 3,
        },
    )
    .await
    .unwrap();
    assert_eq!(first.identity, replay.identity);
    assert_eq!(store.attempts[0].page, store.attempts[1].page);
    assert_eq!(store.attempts[0].scope, store.attempts[1].scope);
    assert_eq!(
        store.attempts[0].metadata.event_ids,
        store.attempts[1].metadata.event_ids
    );
    // Two mock commits establish stable calls, not actual DB duplicate counts.
    assert_eq!(store.inner.committed_pages().len(), 2);
}

#[test]
fn identity_binds_each_target_dimension_parser_revision_and_source_kind() {
    let parser = ImportParser::default();
    let original_mapping = mapping();
    let key = |parser: &ImportParser, mapping: &ImportMapping, kind| {
        offline_import_identity(
            DAILY,
            parser,
            mapping,
            kind,
            OfflineImportOptions::default(),
        )
        .unwrap()
        .checkpoint_key
    };
    let original_key = key(&parser, &original_mapping, SourceKind::Import);
    assert!(original_key.starts_with("offline-file-v1-"));
    assert_eq!(original_key.len(), "offline-file-v1-".len() + 64);

    let mut variants = Vec::new();
    let mut changed = original_mapping.clone();
    changed.workspace_id = Uuid::from_u128(0x33333333_3333_4333_8333_333333333333);
    variants.push(changed);
    let mut changed = original_mapping.clone();
    changed.channel_id = Uuid::from_u128(0x44444444_4444_4444_8444_444444444444);
    variants.push(changed);
    let mut changed = original_mapping.clone();
    changed.team_id = "T_SYN_OTHER".to_owned();
    variants.push(changed);
    let mut changed = original_mapping.clone();
    changed.slack_channel_id = "C_SYN_OTHER".to_owned();
    changed.allowed_channel_ids = vec!["C_SYN_OTHER".to_owned()];
    variants.push(changed);
    let mut changed = original_mapping.clone();
    changed.allowed_channel_ids.push("C_SYN_OTHER".to_owned());
    variants.push(changed);
    for changed in variants {
        assert_ne!(original_key, key(&parser, &changed, SourceKind::Import));
    }
    assert_ne!(
        original_key,
        key(&parser, &original_mapping, SourceKind::History)
    );
    assert_ne!(
        original_key,
        key(&parser, &original_mapping, SourceKind::Event)
    );
    let revised = ImportParser::new("synthetic-offline-parser-v2").unwrap();
    assert_ne!(
        original_key,
        key(&revised, &original_mapping, SourceKind::Import)
    );
}

#[test]
fn allowlist_set_order_and_duplicates_do_not_change_identity() {
    let mut first = mapping();
    first.allowed_channel_ids.push("C_SYN_OTHER".to_owned());
    let mut reordered = first.clone();
    reordered.allowed_channel_ids.reverse();
    reordered.allowed_channel_ids.push("C_SYN_OTHER".to_owned());
    let identity = |mapping: &ImportMapping| {
        offline_import_identity(
            DAILY,
            &ImportParser::default(),
            mapping,
            SourceKind::Import,
            OfflineImportOptions::default(),
        )
        .unwrap()
    };
    assert_eq!(identity(&first), identity(&reordered));
}

#[tokio::test]
async fn same_input_with_changed_mapping_commits_a_separate_scope() {
    let mut store = ProbeStore::default();
    let first_mapping = mapping();
    let mut changed_mapping = first_mapping.clone();
    changed_mapping.workspace_id = Uuid::from_u128(0x33333333_3333_4333_8333_333333333333);
    changed_mapping.channel_id = Uuid::from_u128(0x44444444_4444_4444_8444_444444444444);
    for mapping in [&first_mapping, &changed_mapping] {
        run_offline_import(
            DAILY,
            &mut store,
            &ImportParser::default(),
            mapping,
            provenance(SourceKind::Import),
            OfflineImportOptions::default(),
        )
        .await
        .unwrap();
    }
    let first = &store.attempts[0];
    let changed = &store.attempts[1];
    assert_ne!(first.page.checkpoint_key, changed.page.checkpoint_key);
    assert_ne!(first.scope.scope_key, changed.scope.scope_key);
    assert_ne!(first.page.workspace_id, changed.page.workspace_id);
    assert_ne!(first.page.channel_id, changed.page.channel_id);
    assert_eq!(
        first.metadata.source_file_sha256,
        changed.metadata.source_file_sha256
    );
    assert_eq!(first.metadata.event_ids, changed.metadata.event_ids);
}

#[tokio::test]
async fn json_reformatting_is_a_different_original_file_not_a_replay() {
    let daily_value: serde_json::Value = serde_json::from_slice(DAILY).unwrap();
    let reformatted_value: serde_json::Value = serde_json::from_slice(REFORMATTED).unwrap();
    assert_eq!(daily_value, reformatted_value);
    let mut store = ProbeStore::default();
    for input in [DAILY, REFORMATTED] {
        let report = run_offline_import(
            input,
            &mut store,
            &ImportParser::default(),
            &mapping(),
            provenance(SourceKind::Import),
            OfflineImportOptions::default(),
        )
        .await
        .unwrap();
        assert_eq!(report.identity.source_file_sha256, original_sha(input));
    }
    assert_ne!(
        store.attempts[0].scope.scope_key,
        store.attempts[1].scope.scope_key
    );
    assert_ne!(
        store.attempts[0].metadata.event_ids,
        store.attempts[1].metadata.event_ids
    );
}

#[tokio::test]
async fn mixed_held_records_keep_original_ordinals_and_partial_coverage() {
    let mut store = ProbeStore::default();
    let report = run_offline_import(
        MIXED,
        &mut store,
        &ImportParser::default(),
        &mapping(),
        provenance(SourceKind::Import),
        OfflineImportOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(report.records_seen, 8);
    assert_eq!(report.events_emitted, 2);
    assert_eq!(report.records_held, 6);
    assert_eq!(
        report.held_by_reason,
        BTreeMap::from([
            (HoldReason::UnknownSubtype, 1),
            (HoldReason::MissingIdentifier, 1),
            (HoldReason::InvalidFileMetadata, 1),
            (HoldReason::InvalidTimestamp, 1),
            (HoldReason::DisallowedChannel, 1),
            (HoldReason::UnsupportedShape, 1),
        ])
    );
    assert!(!report.complete);
    assert!(report.partial);
    assert_eq!(store.attempts.len(), 1);
    let metadata = &store.attempts[0].metadata;
    assert_eq!(
        metadata.event_ids,
        vec![event_id(MIXED, 0), event_id(MIXED, 7)]
    );
    assert_eq!(
        metadata
            .held_records
            .iter()
            .map(|held| held.record_index)
            .collect::<Vec<_>>(),
        vec![1, 2, 3, 4, 5, 6]
    );
    assert!(!metadata.complete);
    assert!(metadata.partial);
    assert!(!store.inner.checkpoint_is_complete());
}

#[tokio::test]
async fn all_held_and_empty_files_preserve_existing_parser_audit_behavior() {
    for (input, expected_records, complete) in [(ALL_HELD, 3, false), (EMPTY, 0, true)] {
        let mut store = ProbeStore::default();
        let report = run_offline_import(
            input,
            &mut store,
            &ImportParser::default(),
            &mapping(),
            provenance(SourceKind::Import),
            OfflineImportOptions::default(),
        )
        .await
        .unwrap();
        assert_eq!(report.records_seen, expected_records);
        assert_eq!(report.events_emitted, 0);
        assert_eq!(report.records_held, expected_records);
        assert_eq!(report.complete, complete);
        assert_eq!(report.partial, !complete);
        assert_eq!(store.attempts.len(), 1);
        assert!(store.attempts[0].page.events.is_empty());
        assert_eq!(store.inner.checkpoint_is_complete(), complete);
    }
}

#[tokio::test]
async fn missing_mapping_and_allowlist_fail_before_any_store_access() {
    let mut invalid = Vec::new();
    let mut changed = mapping();
    changed.workspace_id = Uuid::nil();
    invalid.push(changed);
    let mut changed = mapping();
    changed.channel_id = Uuid::nil();
    invalid.push(changed);
    let mut changed = mapping();
    changed.team_id.clear();
    invalid.push(changed);
    let mut changed = mapping();
    changed.slack_channel_id.clear();
    invalid.push(changed);
    let mut changed = mapping();
    changed.allowed_channel_ids.clear();
    invalid.push(changed);
    let mut changed = mapping();
    changed.allowed_channel_ids = vec!["C_SYN_NOT_MAPPED".to_owned()];
    invalid.push(changed);

    for mapping in invalid {
        let mut store = seeded_store().await;
        let error = run_offline_import(
            DAILY,
            &mut store,
            &ImportParser::default(),
            &mapping,
            provenance(SourceKind::Import),
            OfflineImportOptions::default(),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            error,
            ImportRunError::Parse(ArchiveError::InvalidInput(_))
        ));
        assert_seed_unchanged(&store);
    }
}

#[tokio::test]
async fn malformed_json_bad_envelopes_and_invalid_provenance_cannot_advance_checkpoint() {
    for (input, code) in [
        (MALFORMED, "invalid_import_json"),
        (UNSUPPORTED, "unsupported_import_shape"),
        (NOT_OK, "slack_response_not_ok"),
    ] {
        let mut store = seeded_store().await;
        let error = run_offline_import(
            input,
            &mut store,
            &ImportParser::default(),
            &mapping(),
            provenance(SourceKind::Import),
            OfflineImportOptions::default(),
        )
        .await
        .unwrap_err();
        assert!(!format!("{error:?} {error}").contains("SYNTHETIC_OFFLINE_"));
        assert!(matches!(
            error,
            ImportRunError::Parse(ArchiveError::InvalidInput(actual)) if actual == code
        ));
        assert_seed_unchanged(&store);
    }
    let mut store = seeded_store().await;
    let mut invalid = provenance(SourceKind::Import);
    invalid.observed_at.clear();
    let error = run_offline_import(
        DAILY,
        &mut store,
        &ImportParser::default(),
        &mapping(),
        invalid,
        OfflineImportOptions::default(),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        error,
        ImportRunError::Parse(ArchiveError::InvalidInput("invalid_import_provenance"))
    ));
    assert_seed_unchanged(&store);
}

#[tokio::test]
async fn byte_and_record_limits_reject_whole_files_before_store_writes() {
    for (input, options, expected) in [
        (
            DAILY,
            OfflineImportOptions {
                max_input_bytes: DAILY.len() - 1,
                ..OfflineImportOptions::default()
            },
            SourceError::InputTooLarge,
        ),
        (
            // Byte rejection must precede even JSON parsing.
            MALFORMED,
            OfflineImportOptions {
                max_input_bytes: 1,
                ..OfflineImportOptions::default()
            },
            SourceError::InputTooLarge,
        ),
        (
            DAILY,
            OfflineImportOptions {
                max_records: 2,
                ..OfflineImportOptions::default()
            },
            SourceError::RecordLimitExceeded,
        ),
        (
            // All 1001 records would be held: event count cannot bypass the
            // hard whole-file record limit or silently trim the held audit.
            TOO_MANY,
            OfflineImportOptions::default(),
            SourceError::RecordLimitExceeded,
        ),
    ] {
        let mut store = seeded_store().await;
        let error = run_offline_import(
            input,
            &mut store,
            &ImportParser::default(),
            &mapping(),
            provenance(SourceKind::Import),
            options,
        )
        .await
        .unwrap_err();
        assert!(matches!(error, ImportRunError::Source(actual) if actual == expected));
        assert_seed_unchanged(&store);
    }
    assert_eq!(
        ImportParser::default().record_count(TOO_MANY).unwrap(),
        1001
    );
}

#[tokio::test]
async fn invalid_limits_cannot_relax_atomic_page_or_memory_bounds() {
    let default = OfflineImportOptions::default();
    assert_eq!(default.max_records, MAX_INGEST_PAGE_EVENTS);
    assert_eq!(default.max_input_bytes, DEFAULT_OFFLINE_INPUT_BYTES);
    for options in [
        OfflineImportOptions {
            max_input_bytes: 0,
            ..default
        },
        OfflineImportOptions {
            max_input_bytes: MAX_OFFLINE_INPUT_BYTES + 1,
            ..default
        },
        OfflineImportOptions {
            max_records: 0,
            ..default
        },
        OfflineImportOptions {
            max_records: MAX_INGEST_PAGE_EVENTS + 1,
            ..default
        },
    ] {
        let mut store = seeded_store().await;
        let error = run_offline_import(
            DAILY,
            &mut store,
            &ImportParser::default(),
            &mapping(),
            provenance(SourceKind::Import),
            options,
        )
        .await
        .unwrap_err();
        assert!(matches!(
            error,
            ImportRunError::Parse(ArchiveError::InvalidInput(_))
        ));
        assert_seed_unchanged(&store);
    }
}

#[tokio::test]
async fn store_failure_preserves_committed_checkpoint_and_retry_is_identical() {
    let mut store = seeded_store().await;
    let prior_page = store.inner.committed_pages()[0].clone();
    let prior_metadata = store.inner.committed_metadata()[0].clone();
    store.fail_next = true;
    let error = run_offline_import(
        MIXED,
        &mut store,
        &ImportParser::default(),
        &mapping(),
        provenance(SourceKind::Import),
        OfflineImportOptions::default(),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        error,
        ImportRunError::Store(StoreError::TransactionFailed)
    ));
    assert_eq!(store.inner.checkpoint(), Some(PRIOR_CURSOR));
    assert_eq!(store.inner.committed_pages(), &[prior_page]);
    assert_eq!(store.inner.committed_metadata(), &[prior_metadata]);
    assert_eq!(store.attempts.len(), 1);
    let failed_attempt = store.attempts[0].clone();

    let retry = run_offline_import(
        MIXED,
        &mut store,
        &ImportParser::default(),
        &mapping(),
        provenance(SourceKind::Import),
        OfflineImportOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(store.attempts.len(), 2);
    assert_eq!(failed_attempt, store.attempts[1]);
    assert_eq!(
        retry.identity.checkpoint_key,
        failed_attempt.scope.scope_key
    );
    assert!(retry.partial);
    assert_eq!(store.inner.committed_pages().len(), 2);
    assert_eq!(store.cursor_expiry_calls, 0);
}

#[tokio::test]
async fn summary_excludes_source_labels_bodies_file_names_urls_and_held_event_hints() {
    for input in [DAILY, API, MIXED, ALL_HELD] {
        let mut store = ProbeStore::default();
        let report = run_offline_import(
            input,
            &mut store,
            &ImportParser::default(),
            &mapping(),
            provenance(SourceKind::Import),
            OfflineImportOptions::default(),
        )
        .await
        .unwrap();
        let serialized = serde_json::to_string(&report).unwrap();
        let debug = format!("{report:?}");
        for output in [&serialized, &debug] {
            assert!(!output.contains("SYNTHETIC_OFFLINE_"));
            assert!(!output.contains("synthetic/private/source-label.json"));
            assert!(!output.contains("https://"));
            assert!(!output.contains("E_SYN_OFFLINE_HELD"));
            assert!(!output.contains("observed_at"));
        }
    }
}

#[tokio::test]
async fn uncertain_store_outcomes_keep_summary_partial_without_rewriting_parser_metadata() {
    let ingest = IngestReport {
        applied: 2,
        uncertain: 1,
        ..IngestReport::default()
    };
    let mut store = ProbeStore {
        outcome: Some(ImportCommitOutcome {
            ingest: ingest.clone(),
        }),
        ..ProbeStore::default()
    };
    let report = run_offline_import(
        DAILY,
        &mut store,
        &ImportParser::default(),
        &mapping(),
        provenance(SourceKind::Import),
        OfflineImportOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(report.ingest, ingest);
    assert!(report.partial);
    assert!(!report.complete);
    assert_eq!(report.records_held, 0);
    assert!(store.attempts[0].metadata.complete);
    assert!(!store.attempts[0].metadata.partial);
}

#[tokio::test]
async fn edited_older_deleted_and_late_snapshots_forward_original_order_and_source_versions() {
    let mut store = ProbeStore::default();
    let report = run_offline_import(
        SNAPSHOTS,
        &mut store,
        &ImportParser::default(),
        &mapping(),
        ImportProvenance::new(
            "synthetic-snapshot-order",
            "2099-01-01T00:00:00Z",
            SourceKind::Import,
        )
        .unwrap(),
        OfflineImportOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(report.events_emitted, 4);
    let events = &store.attempts[0].page.events;
    assert_eq!(
        events
            .iter()
            .map(|event| event.source_version.as_str())
            .collect::<Vec<_>>(),
        vec![
            "1700000831.000001",
            "1700000830.000001",
            "1700000830.000001",
            "1700000830.000001",
        ]
    );
    assert!(
        events
            .iter()
            .all(|event| event.source.ts.as_str() == "1700000830.000001")
    );
    assert!(matches!(events[2].change, Change::Delete));
    assert_eq!(
        events
            .iter()
            .map(|event| event.event_id.clone())
            .collect::<Vec<_>>(),
        (0..4)
            .map(|index| event_id(SNAPSHOTS, index))
            .collect::<Vec<_>>()
    );
    // No stale/tombstoned outcome assertion: MockImportStore cannot prove it.
}
