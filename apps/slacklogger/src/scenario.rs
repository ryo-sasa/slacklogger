//! Staged, fixed-scope synthetic event-ordering scenario for D0.
//!
//! The input is checked in and parsed by archive-core's normal fixture parser.
//! This module deliberately accepts no workspace, channel, source ID, body,
//! path, or network input from the CLI.

use std::collections::BTreeSet;

use archive_adapters::PgStore;
use archive_core::{
    ApplyOutcome, ArchiveError, Change, IngestEvent, SourceKind, parse_synthetic_fixture,
};
use clap::Subcommand;
use uuid::Uuid;

const SCENARIO_JSON: &str = include_str!("../../../tests/fixtures/slack/d0_scenario.json");

pub const SCENARIO_WORKSPACE_ID: &str = "11111111-1111-4111-8111-111111111111";
pub const SCENARIO_CHANNEL_ID: &str = "22222222-2222-4222-8222-222222222222";
pub const SCENARIO_PRINCIPAL_ID: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
pub const SCENARIO_SLACK_TEAM_ID: &str = "T_SYN_A";
pub const SCENARIO_SLACK_CHANNEL_ID: &str = "C_SYN_A";
pub const SCENARIO_SLACK_USER_ID: &str = "U_SYN_A";
pub const SCENARIO_SOURCE_TS: &str = "1700000900.000001";
pub const SCENARIO_EDIT_VERSION: &str = "1700000901.000001";
pub const SCENARIO_DELETE_VERSION: &str = "1700000902.000001";

const EVENT_NEW: &str = "evt-d0-scenario-new-v1";
const EVENT_EDIT: &str = "evt-d0-scenario-edit-v1";
const EVENT_REVERSE: &str = "evt-d0-scenario-reverse-v1";
const EVENT_DELETE: &str = "evt-d0-scenario-delete-v1";
const EVENT_LATE_IMPORT: &str = "evt-d0-scenario-late-import-v1";
const EVENT_IDS: [&str; 5] = [
    EVENT_NEW,
    EVENT_EDIT,
    EVENT_REVERSE,
    EVENT_DELETE,
    EVENT_LATE_IMPORT,
];
const EDITED_BODY: &str = "D0固定シナリオの編集後に見える合成本文です。";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Subcommand)]
pub enum Stage {
    New,
    Edit,
    Resend,
    Reverse,
    Delete,
}

impl Stage {
    pub const fn label(self) -> &'static str {
        match self {
            Self::New => "new",
            Self::Edit => "edit",
            Self::Resend => "resend",
            Self::Reverse => "reverse",
            Self::Delete => "delete",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StageReport {
    pub outcome: ApplyOutcome,
    /// The delete stage also delivers a distinct, older import after the
    /// tombstone so that the final step exercises the no-resurrection fence.
    pub post_delete_import: Option<ApplyOutcome>,
}

pub async fn apply_stage(store: &PgStore, stage: Stage) -> Result<StageReport, ArchiveError> {
    let events = load_scenario_events()?;
    validate_fixed_target(store).await?;
    let outcome = match stage {
        Stage::New | Stage::Edit | Stage::Reverse => {
            store.apply_event(event_for_stage(&events, stage)?).await?
        }
        // Resend the exact typed edit event (including its original event ID).
        Stage::Resend => store.apply_event(event_for_stage(&events, stage)?).await?,
        Stage::Delete => {
            let delete = store
                .apply_event(event_by_id(&events, EVENT_DELETE)?)
                .await?;
            let late_import = store
                .apply_event(event_by_id(&events, EVENT_LATE_IMPORT)?)
                .await?;
            return Ok(StageReport {
                outcome: delete,
                post_delete_import: Some(late_import),
            });
        }
    };
    Ok(StageReport {
        outcome,
        post_delete_import: None,
    })
}

fn event_for_stage(events: &[IngestEvent], stage: Stage) -> Result<IngestEvent, ArchiveError> {
    let event_id = match stage {
        Stage::New => EVENT_NEW,
        Stage::Edit | Stage::Resend => EVENT_EDIT,
        Stage::Reverse => EVENT_REVERSE,
        Stage::Delete => {
            return Err(ArchiveError::InvalidInput("invalid_d0_scenario_stage"));
        }
    };
    event_by_id(events, event_id)
}

pub const fn outcome_label(outcome: ApplyOutcome) -> &'static str {
    match outcome {
        ApplyOutcome::Applied => "applied",
        ApplyOutcome::Duplicate => "duplicate",
        ApplyOutcome::Stale => "stale",
        ApplyOutcome::Tombstoned => "tombstoned",
        ApplyOutcome::Uncertain => "uncertain",
    }
}

fn fixed_uuid(value: &str) -> Result<Uuid, ArchiveError> {
    Uuid::parse_str(value).map_err(|_| ArchiveError::InvalidInput("invalid_d0_scenario_fixture"))
}

async fn validate_fixed_target(store: &PgStore) -> Result<(), ArchiveError> {
    let target_matches = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (
             SELECT 1
             FROM workspaces w
             JOIN channels c ON c.workspace_id = w.id
             JOIN collection_targets ct
               ON ct.workspace_id = w.id AND ct.channel_id = c.id
             WHERE w.id = $1 AND w.slack_team_id = $2 AND w.state = 'enabled'
               AND c.id = $3 AND c.slack_channel_id = $4 AND public.channel_kind_admitted(c.workspace_id, c.kind)
               AND c.archived = false AND c.collected = true
               AND ct.approved_scope = 'messages' AND ct.enabled = true
         )",
    )
    .bind(fixed_uuid(SCENARIO_WORKSPACE_ID)?)
    .bind(SCENARIO_SLACK_TEAM_ID)
    .bind(fixed_uuid(SCENARIO_CHANNEL_ID)?)
    .bind(SCENARIO_SLACK_CHANNEL_ID)
    .fetch_one(store.pool())
    .await
    .map_err(|_| ArchiveError::Unavailable)?;
    if !target_matches {
        return Err(ArchiveError::NotFound);
    }
    Ok(())
}

fn event_by_id(events: &[IngestEvent], event_id: &str) -> Result<IngestEvent, ArchiveError> {
    events
        .iter()
        .find(|event| event.event_id == event_id)
        .cloned()
        .ok_or(ArchiveError::InvalidInput("invalid_d0_scenario_fixture"))
}

fn load_scenario_events() -> Result<Vec<IngestEvent>, ArchiveError> {
    let events = parse_synthetic_fixture(SCENARIO_JSON)?;
    let workspace_id = fixed_uuid(SCENARIO_WORKSPACE_ID)?;
    if events.len() != EVENT_IDS.len() {
        return Err(ArchiveError::InvalidInput("invalid_d0_scenario_fixture"));
    }

    let mut seen = BTreeSet::new();
    for event in &events {
        if event.workspace_id != workspace_id
            || event.source.team_id != SCENARIO_SLACK_TEAM_ID
            || event.source.channel_id != SCENARIO_SLACK_CHANNEL_ID
            || event.source.ts.as_str() != SCENARIO_SOURCE_TS
            || !EVENT_IDS.contains(&event.event_id.as_str())
            || !seen.insert(event.event_id.as_str())
        {
            return Err(ArchiveError::InvalidInput("invalid_d0_scenario_fixture"));
        }
    }
    if EVENT_IDS.iter().any(|event_id| !seen.contains(event_id)) {
        return Err(ArchiveError::InvalidInput("invalid_d0_scenario_fixture"));
    }

    let new = event_by_id(&events, EVENT_NEW)?;
    let edit = event_by_id(&events, EVENT_EDIT)?;
    let reverse = event_by_id(&events, EVENT_REVERSE)?;
    let delete = event_by_id(&events, EVENT_DELETE)?;
    let late_import = event_by_id(&events, EVENT_LATE_IMPORT)?;
    if new.source_kind != SourceKind::Event
        || edit.source_kind != SourceKind::Event
        || reverse.source_kind != SourceKind::Event
        || delete.source_kind != SourceKind::Event
        || late_import.source_kind != SourceKind::Import
        || new.source_version.as_str() != SCENARIO_SOURCE_TS
        || edit.source_version.as_str() != SCENARIO_EDIT_VERSION
        || delete.source_version.as_str() != SCENARIO_DELETE_VERSION
        || reverse.source_version.as_str() != SCENARIO_SOURCE_TS
        || !matches!(&new.change, Change::Upsert { .. })
        || !matches!(&edit.change, Change::Upsert { text, .. } if text == EDITED_BODY)
        || !matches!(&reverse.change, Change::Upsert { .. })
        || !matches!(&delete.change, Change::Delete)
        || !matches!(&late_import.change, Change::Upsert { .. })
        || edit.source_version <= new.source_version
        || reverse.source_version >= edit.source_version
        || delete.source_version <= edit.source_version
        || late_import.source_version >= delete.source_version
    {
        return Err(ArchiveError::InvalidInput("invalid_d0_scenario_fixture"));
    }
    Ok(events)
}

#[cfg(test)]
mod tests {
    use super::*;
    use archive_core::{ArchiveError, AuthContext, PageRequest};
    use sqlx::postgres::PgConnectOptions;
    use std::str::FromStr;

    #[test]
    fn fixture_parser_accepts_only_the_fixed_workspace_channel_and_source_key() {
        let events = load_scenario_events().unwrap();
        let workspace_id = fixed_uuid(SCENARIO_WORKSPACE_ID).unwrap();
        assert!(events.iter().all(|event| {
            event.workspace_id == workspace_id
                && event.source.team_id == SCENARIO_SLACK_TEAM_ID
                && event.source.channel_id == SCENARIO_SLACK_CHANNEL_ID
                && event.source.ts.as_str() == SCENARIO_SOURCE_TS
        }));
        assert!(events.iter().all(|event| event.change.validate().is_ok()));
    }

    #[test]
    fn stage_events_make_resend_reverse_and_post_delete_checks_distinct() {
        let events = load_scenario_events().unwrap();
        let new = event_by_id(&events, EVENT_NEW).unwrap();
        let edit = event_by_id(&events, EVENT_EDIT).unwrap();
        let resend = event_for_stage(&events, Stage::Resend).unwrap();
        let reverse = event_by_id(&events, EVENT_REVERSE).unwrap();
        let delete = event_by_id(&events, EVENT_DELETE).unwrap();
        let late_import = event_by_id(&events, EVENT_LATE_IMPORT).unwrap();

        assert!(resend.event_id == edit.event_id && resend.stable_hash() == edit.stable_hash());
        assert!(edit.event_id == EVENT_EDIT);
        assert!(new.event_id != reverse.event_id);
        assert!(reverse.source_version < edit.source_version);
        assert!(delete.source_version > edit.source_version);
        assert!(late_import.source_version < delete.source_version);
        assert!(late_import.source_kind == SourceKind::Import);
        assert!(matches!(edit.change, Change::Upsert { .. }));
        assert!(matches!(delete.change, Change::Delete));
        assert!(matches!(late_import.change, Change::Upsert { .. }));
    }

    /// This end-to-end test intentionally mutates only the dedicated synthetic
    /// `*_test` database. It is ignored in ordinary Mac runs; the assigned
    /// WSL verifier runs it only against a fresh, seeded D0 test database.
    #[tokio::test]
    #[ignore = "requires a fresh, migrated and seeded D0 PostgreSQL test database"]
    async fn pgstore_staged_scenario_is_monotonic_idempotent_and_tombstoned() {
        let mode = std::env::var("SLACKLOGGER_MODE").ok();
        assert!(
            super::super::validate_d0_mode(mode.as_deref()).is_ok(),
            "the staged scenario integration test requires D0 mode"
        );
        let database_url = match std::env::var("DATABASE_URL") {
            Ok(value) => value,
            Err(_) => panic!("the staged scenario integration test requires DATABASE_URL"),
        };
        let options = match PgConnectOptions::from_str(&database_url) {
            Ok(options) => options,
            Err(_) => panic!("the staged scenario test database URL is invalid"),
        };
        assert!(
            matches!(
                options.get_database(),
                Some("slacklogger_test" | "slacklogger_tde_test")
            ),
            "the staged scenario integration test is restricted to a D0 *_test database"
        );
        assert!(
            super::super::validate_database_options(
                &options,
                super::super::DatabaseRole::Application
            )
            .is_ok(),
            "the staged scenario test database endpoint or role is not approved"
        );
        let workspace_id = fixed_uuid(SCENARIO_WORKSPACE_ID).unwrap();
        let channel_id = fixed_uuid(SCENARIO_CHANNEL_ID).unwrap();
        let store = match super::super::connect_store_with_provider(None).await {
            Ok(store) => store,
            Err(_) => panic!("the staged scenario test database is unavailable"),
        };
        let event_ids = EVENT_IDS.map(str::to_owned).to_vec();
        let key_used = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (
                 SELECT 1 FROM messages
                 WHERE workspace_id = $1 AND source_channel_id = $2 AND source_ts = $3
             ) OR EXISTS (
                 SELECT 1 FROM deletion_tombstones
                 WHERE workspace_id = $1 AND channel_id = $4 AND source_ts = $3
             ) OR EXISTS (
                 SELECT 1 FROM event_inbox
                 WHERE workspace_id = $1 AND event_id = ANY($5)
             )",
        )
        .bind(workspace_id)
        .bind(SCENARIO_SLACK_CHANNEL_ID)
        .bind(SCENARIO_SOURCE_TS)
        .bind(channel_id)
        .bind(event_ids)
        .fetch_one(store.pool())
        .await;
        let key_used = match key_used {
            Ok(value) => value,
            Err(_) => panic!("the staged scenario test preflight failed"),
        };
        assert!(
            !key_used,
            "the staged scenario source key must be unused in the dedicated test database"
        );

        assert!(matches!(
            apply_stage(&store, Stage::New).await,
            Ok(StageReport {
                outcome: ApplyOutcome::Applied,
                post_delete_import: None
            })
        ));
        assert!(matches!(
            apply_stage(&store, Stage::Edit).await,
            Ok(StageReport {
                outcome: ApplyOutcome::Applied,
                post_delete_import: None
            })
        ));
        assert!(matches!(
            apply_stage(&store, Stage::Resend).await,
            Ok(StageReport {
                outcome: ApplyOutcome::Duplicate,
                post_delete_import: None
            })
        ));
        assert!(matches!(
            apply_stage(&store, Stage::Reverse).await,
            Ok(StageReport {
                outcome: ApplyOutcome::Stale,
                post_delete_import: None
            })
        ));

        let auth = AuthContext {
            principal_id: fixed_uuid(SCENARIO_PRINCIPAL_ID).unwrap(),
        };
        let before_delete = store
            .messages(
                &auth,
                workspace_id,
                channel_id,
                PageRequest {
                    limit: 200,
                    cursor: None,
                },
            )
            .await
            .expect("the fixed D0 timeline must remain authorized");
        let current = before_delete
            .items
            .iter()
            .find(|message| message.source.ts == SCENARIO_SOURCE_TS)
            .expect("the scenario message must be visible before delete");
        assert!(
            current.content_version == SCENARIO_EDIT_VERSION
                && current.body.text == EDITED_BODY
                && current.state == "visible",
            "the reverse-order event must not roll the visible edit back"
        );
        let message_id = current.id;

        assert!(matches!(
            apply_stage(&store, Stage::Delete).await,
            Ok(StageReport {
                outcome: ApplyOutcome::Applied,
                post_delete_import: Some(ApplyOutcome::Tombstoned)
            })
        ));
        let after_delete = store
            .messages(
                &auth,
                workspace_id,
                channel_id,
                PageRequest {
                    limit: 200,
                    cursor: None,
                },
            )
            .await
            .expect("the fixed D0 timeline must remain authorized");
        assert!(
            !after_delete
                .items
                .iter()
                .any(|message| message.source.ts == SCENARIO_SOURCE_TS)
        );
        assert!(matches!(
            store.message(&auth, workspace_id, message_id).await,
            Err(ArchiveError::NotFound)
        ));
    }
}
