//! Explicit bindings shared by the public-channel collector and import planner.
//!
//! A valid document identifies approved targets; it does not prove current Slack
//! visibility, membership, database identity, or permission to commit a page.
//!
//! A private channel is an ordinary target of the same frozen plan. It is marked
//! `channel_kind = "private"`; public targets omit the field, so every public-only
//! plan keeps its exact bytes and SHA-256. Whether a private target may be used at
//! all is decided by the workspace policy in the database, not by this document.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::ArchiveError;

pub const MAX_PUBLIC_COLLECTION_TARGETS: usize = 512;

/// The database kind a plan target was approved as. `Public` is the default and
/// is never written; `Private` is written only for a private channel.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PublicChannelKind {
    #[default]
    Public,
    Private,
}

impl PublicChannelKind {
    pub fn is_public(&self) -> bool {
        matches!(self, Self::Public)
    }

    /// The value of `channels.kind` that this approval requires.
    pub fn database_kind(self) -> &'static str {
        match self {
            Self::Public => "public",
            Self::Private => "private",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublicTargetBinding {
    pub workspace_id: Uuid,
    pub channel_id: Uuid,
    pub slack_team_id: String,
    pub slack_channel_id: String,
    pub mapping_evidence_hash: String,
    #[serde(default, skip_serializing_if = "PublicChannelKind::is_public")]
    pub channel_kind: PublicChannelKind,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublicCollectionPlan {
    pub version: u32,
    pub database_identity: Uuid,
    pub db_logical_hash: String,
    pub workspace_id: Uuid,
    pub slack_team_id: String,
    pub targets: Vec<PublicTargetBinding>,
}

impl PublicTargetBinding {
    pub fn validate(&self) -> Result<(), ArchiveError> {
        if self.workspace_id.is_nil()
            || self.channel_id.is_nil()
            || !slack_id(&self.slack_team_id, b'T')
            || !slack_id(&self.slack_channel_id, b'C')
            || !sha256_hex(&self.mapping_evidence_hash)
        {
            return Err(ArchiveError::InvalidInput("public_target_binding"));
        }
        Ok(())
    }
}

impl PublicCollectionPlan {
    pub fn validate(&self) -> Result<(), ArchiveError> {
        if self.version != 1
            || self.database_identity.is_nil()
            || self.workspace_id.is_nil()
            || !slack_id(&self.slack_team_id, b'T')
            || !sha256_hex(&self.db_logical_hash)
            || self.targets.is_empty()
            || self.targets.len() > MAX_PUBLIC_COLLECTION_TARGETS
        {
            return Err(ArchiveError::InvalidInput("public_collection_plan"));
        }
        let mut internal = HashSet::new();
        let mut external = HashSet::new();
        for target in &self.targets {
            target.validate()?;
            if target.workspace_id != self.workspace_id
                || target.slack_team_id != self.slack_team_id
                || !internal.insert(target.channel_id)
                || !external.insert(target.slack_channel_id.as_str())
            {
                return Err(ArchiveError::InvalidInput("public_collection_plan"));
            }
        }
        Ok(())
    }
}

fn slack_id(value: &str, prefix: u8) -> bool {
    (9..=32).contains(&value.len())
        && value.as_bytes()[0] == prefix
        && value
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

fn sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan() -> PublicCollectionPlan {
        let workspace_id = Uuid::from_u128(1);
        PublicCollectionPlan {
            version: 1,
            database_identity: Uuid::from_u128(2),
            db_logical_hash: "a".repeat(64),
            workspace_id,
            slack_team_id: "T00000001".into(),
            targets: vec![
                PublicTargetBinding {
                    workspace_id,
                    channel_id: Uuid::from_u128(3),
                    slack_team_id: "T00000001".into(),
                    slack_channel_id: "C00000001".into(),
                    mapping_evidence_hash: "b".repeat(64),
                    channel_kind: PublicChannelKind::Public,
                },
                PublicTargetBinding {
                    workspace_id,
                    channel_id: Uuid::from_u128(4),
                    slack_team_id: "T00000001".into(),
                    slack_channel_id: "C00000002".into(),
                    mapping_evidence_hash: "c".repeat(64),
                    channel_kind: PublicChannelKind::Public,
                },
            ],
        }
    }

    #[test]
    fn rejects_mixed_workspaces_and_ambiguous_channel_bindings() {
        assert!(plan().validate().is_ok());
        let mut mixed = plan();
        mixed.targets[1].workspace_id = Uuid::from_u128(9);
        assert!(mixed.validate().is_err());
        let mut mixed_team = plan();
        mixed_team.targets[1].slack_team_id = "T00000009".into();
        assert!(mixed_team.validate().is_err());
        let mut duplicate_internal = plan();
        duplicate_internal.targets[1].channel_id = duplicate_internal.targets[0].channel_id;
        assert!(duplicate_internal.validate().is_err());
        let mut duplicate_external = plan();
        duplicate_external.targets[1].slack_channel_id =
            duplicate_external.targets[0].slack_channel_id.clone();
        assert!(duplicate_external.validate().is_err());
    }

    #[test]
    fn rejects_unknown_fields_and_unbounded_or_invalid_plans() {
        let mut json = serde_json::to_value(plan()).unwrap();
        json["allow_all"] = true.into();
        assert!(serde_json::from_value::<PublicCollectionPlan>(json).is_err());
        let mut empty = plan();
        empty.targets.clear();
        assert!(empty.validate().is_err());
        let mut invalid = plan();
        invalid.targets[0].slack_channel_id = "G00000001".into();
        assert!(invalid.validate().is_err());
        let mut invalid_digest = plan();
        invalid_digest.db_logical_hash = "A".repeat(64);
        assert!(invalid_digest.validate().is_err());
        let mut overflow = plan();
        overflow.targets = vec![overflow.targets[0].clone(); MAX_PUBLIC_COLLECTION_TARGETS + 1];
        assert!(overflow.validate().is_err());
    }

    #[test]
    fn public_only_plan_serializes_without_channel_kind() {
        let json = serde_json::to_string(&plan()).unwrap();
        assert!(
            !json.contains("channel_kind"),
            "public targets must keep the old bytes"
        );
    }

    #[test]
    fn private_target_round_trips_and_is_detected() {
        let mut private = plan();
        private.targets[1].channel_kind = PublicChannelKind::Private;
        let json = serde_json::to_value(&private).unwrap();
        assert_eq!(json["targets"][1]["channel_kind"], "private");
        assert!(json["targets"][0].get("channel_kind").is_none());
        let parsed: PublicCollectionPlan = serde_json::from_value(json).unwrap();
        assert_eq!(parsed, private);
        assert!(private.validate().is_ok());
    }

    #[test]
    fn unknown_or_explicit_public_kind_strings_are_not_the_private_form() {
        let mut json = serde_json::to_value(plan()).unwrap();
        json["targets"][0]["channel_kind"] = "shared".into();
        assert!(serde_json::from_value::<PublicCollectionPlan>(json.clone()).is_err());
        json["targets"][0]["channel_kind"] = "unknown".into();
        assert!(serde_json::from_value::<PublicCollectionPlan>(json).is_err());
        // An explicit "public" parses to the default kind; the Python canonical form
        // never writes it, so the plan bytes still differ from the canonical public plan.
        let mut explicit = serde_json::to_value(plan()).unwrap();
        explicit["targets"][0]["channel_kind"] = "public".into();
        let parsed: PublicCollectionPlan = serde_json::from_value(explicit).unwrap();
        assert_eq!(parsed.targets[0].channel_kind, PublicChannelKind::Public);
    }

    #[test]
    fn database_kind_names_match_the_channel_kind_column() {
        assert_eq!(PublicChannelKind::Public.database_kind(), "public");
        assert_eq!(PublicChannelKind::Private.database_kind(), "private");
    }
}
