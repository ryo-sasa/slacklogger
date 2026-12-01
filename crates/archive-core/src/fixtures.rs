//! Synthetic-only Slack input used by D0 tests.
//!
//! The fixture file is intentionally checked into `tests/fixtures/slack` and
//! contains no real export data, tokens, URLs, or company identifiers.

use serde_json::from_str;
use uuid::Uuid;

use crate::{ArchiveError, IngestEvent};

const FIXTURE_JSON: &str = include_str!("../../../tests/fixtures/slack/core_fixture.json");

pub const SYNTHETIC_FIXTURE_ID: &str = "slacklogger-d0-core-v1";

/// In-process source used by D0 ingestion tests.  It only serves the checked
/// in synthetic fixture and has no network or filesystem access.
#[derive(Clone, Debug, Default)]
pub struct FakeSlackSource {
    fixture: SyntheticFixture,
}

impl FakeSlackSource {
    pub fn new() -> Self {
        Self {
            fixture: SyntheticFixture::default(),
        }
    }

    pub fn fixture(&self) -> &SyntheticFixture {
        &self.fixture
    }

    pub fn events(&self) -> &[IngestEvent] {
        &self.fixture.events
    }

    pub fn into_events(self) -> Vec<IngestEvent> {
        self.fixture.events
    }
}

#[derive(Clone, Debug)]
pub struct SyntheticFixture {
    pub workspace_a: Uuid,
    pub workspace_b: Uuid,
    pub principal_a: Uuid,
    pub principal_b: Uuid,
    pub channel_a: Uuid,
    pub channel_b: Uuid,
    pub events: Vec<IngestEvent>,
}

impl SyntheticFixture {
    pub fn load() -> Result<Self, ArchiveError> {
        let events = parse_synthetic_fixture(FIXTURE_JSON)?;
        Ok(Self {
            workspace_a: parse_uuid("11111111-1111-4111-8111-111111111111"),
            workspace_b: parse_uuid("99999999-9999-4999-8999-999999999999"),
            principal_a: parse_uuid("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"),
            principal_b: parse_uuid("bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb"),
            channel_a: parse_uuid("22222222-2222-4222-8222-222222222222"),
            channel_b: parse_uuid("88888888-8888-4888-8888-888888888888"),
            events,
        })
    }

    pub fn json() -> &'static str {
        FIXTURE_JSON
    }
}

fn parse_uuid(value: &str) -> Uuid {
    Uuid::parse_str(value).expect("checked-in synthetic UUID must parse")
}

impl Default for SyntheticFixture {
    fn default() -> Self {
        Self::load().expect("checked-in synthetic fixture must parse")
    }
}

pub fn parse_synthetic_fixture(input: &str) -> Result<Vec<IngestEvent>, ArchiveError> {
    let events: Vec<IngestEvent> =
        from_str(input).map_err(|_| ArchiveError::InvalidInput("invalid_synthetic_fixture"))?;
    for event in &events {
        event.validate()?;
    }
    Ok(events)
}

pub fn synthetic_fixture() -> SyntheticFixture {
    SyntheticFixture::default()
}

pub fn synthetic_fixture_events() -> Vec<IngestEvent> {
    synthetic_fixture().events
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Change, SourceKind};

    #[test]
    fn fixture_is_parseable_and_only_contains_expected_tenants() {
        let fixture = SyntheticFixture::load().unwrap();
        assert_eq!(fixture.events.len(), 10);
        assert!(fixture.events.iter().all(|event| {
            event.workspace_id == fixture.workspace_a || event.workspace_id == fixture.workspace_b
        }));
        assert!(
            fixture
                .events
                .iter()
                .any(|event| event.workspace_id == fixture.workspace_b)
        );
    }

    #[test]
    fn fixture_covers_ordering_duplicate_bot_tombstone_and_files() {
        let fixture = SyntheticFixture::default();
        let child_index = fixture
            .events
            .iter()
            .position(|event| event.event_id == "evt-child-before-parent")
            .unwrap();
        let parent_index = fixture
            .events
            .iter()
            .position(|event| event.event_id == "evt-parent")
            .unwrap();
        assert!(child_index < parent_index);

        let edit_index = fixture
            .events
            .iter()
            .position(|event| event.event_id == "evt-edit-new")
            .unwrap();
        let stale_index = fixture
            .events
            .iter()
            .position(|event| event.event_id == "evt-history-stale")
            .unwrap();
        assert!(edit_index < stale_index);

        let delete_index = fixture
            .events
            .iter()
            .position(|event| event.event_id == "evt-delete")
            .unwrap();
        let import_index = fixture
            .events
            .iter()
            .position(|event| event.event_id == "evt-import-after-delete")
            .unwrap();
        assert!(delete_index < import_index);

        let duplicate_count = fixture
            .events
            .iter()
            .filter(|event| event.event_id == "evt-duplicate")
            .count();
        assert_eq!(duplicate_count, 2);

        let bot = fixture
            .events
            .iter()
            .find(|event| event.event_id == "evt-bot-file")
            .unwrap();
        match &bot.change {
            Change::Upsert {
                author_id,
                subtype,
                files,
                ..
            } => {
                assert_eq!(author_id, "U_SYN_BOT");
                assert_eq!(subtype.as_deref(), Some("bot_message"));
                assert_eq!(files.len(), 1);
            }
            Change::Delete => panic!("bot fixture must be an upsert"),
        }
        assert!(
            fixture
                .events
                .iter()
                .any(|event| event.source_kind == SourceKind::Import)
        );
    }
}
