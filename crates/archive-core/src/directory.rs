//! Content-free, complete workspace directory evidence for trusted provisioning.
//! A directory entry is not browser ownership proof: signed OIDC must still match
//! the exact team/user tuple before a session can be issued.

use std::collections::BTreeSet;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::membership::{MAX_MEMBERSHIP_VIEWERS, valid_slack_id};

pub const MAX_DIRECTORY_MEMBERS: usize = 10_000;
pub const MAX_DIRECTORY_PAGES: u32 = 1000;
pub const MAX_DIRECTORY_NAME_CHARS: usize = 256;
pub const MAX_DIRECTORY_TARGETS: usize = 512;

/// Classification from explicit users.list attributes, not a client assertion
/// that an account is active. Unknown/missing flags never become Personal.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DirectoryAccountKind {
    Personal,
    Deleted,
    Bot,
    Guest,
    Foreign,
    Unknown,
    Absent,
}

impl DirectoryAccountKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Personal => "personal",
            Self::Deleted => "deleted",
            Self::Bot => "bot",
            Self::Guest => "guest",
            Self::Foreign => "foreign",
            Self::Unknown => "unknown",
            Self::Absent => "absent",
        }
    }

    pub fn from_stored(value: &str) -> Result<Self, DirectoryError> {
        match value {
            "personal" => Ok(Self::Personal),
            "deleted" => Ok(Self::Deleted),
            "bot" => Ok(Self::Bot),
            "guest" => Ok(Self::Guest),
            "foreign" => Ok(Self::Foreign),
            "unknown" => Ok(Self::Unknown),
            "absent" => Ok(Self::Absent),
            _ => Err(DirectoryError::Incomplete),
        }
    }
}

/// Account registration is workspace-scoped, not collection-channel-scoped.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceDirectoryScope {
    pub workspace_id: Uuid,
    pub team_id: String,
}

impl WorkspaceDirectoryScope {
    pub fn validate(&self) -> Result<(), DirectoryError> {
        if self.workspace_id.is_nil() || !valid_slack_id(&self.team_id, b"T") {
            return Err(DirectoryError::Configuration);
        }
        Ok(())
    }

    /// Explicit target bindings only; names never establish a mapping. An empty
    /// explicit list retires channel authority without stopping workspace login.
    pub fn validate_targets(&self, targets: &[DirectoryScope]) -> Result<(), DirectoryError> {
        self.validate()?;
        if targets.len() > MAX_DIRECTORY_TARGETS {
            return Err(DirectoryError::Configuration);
        }
        let mut internal = BTreeSet::new();
        let mut external = BTreeSet::new();
        for target in targets {
            target.validate()?;
            if target.workspace_id != self.workspace_id
                || target.team_id != self.team_id
                || !internal.insert(target.channel_id)
                || !external.insert(&target.channel_slack_id)
            {
                return Err(DirectoryError::Configuration);
            }
        }
        Ok(())
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DirectoryScope {
    pub workspace_id: Uuid,
    pub team_id: String,
    pub channel_id: Uuid,
    pub channel_slack_id: String,
}

impl DirectoryScope {
    pub fn workspace_scope(&self) -> WorkspaceDirectoryScope {
        WorkspaceDirectoryScope {
            workspace_id: self.workspace_id,
            team_id: self.team_id.clone(),
        }
    }

    /// Structural validation only. The store must also check that these exact
    /// IDs bind an existing, enabled workspace and approved public target.
    pub fn validate(&self) -> Result<(), DirectoryError> {
        if self.workspace_id.is_nil()
            || self.channel_id.is_nil()
            || !valid_slack_id(&self.team_id, b"T")
            || !valid_slack_id(&self.channel_slack_id, b"C")
        {
            return Err(DirectoryError::Configuration);
        }
        Ok(())
    }
}

/// Only the minimal account metadata needed by provisioning. No email, message,
/// avatar URL, raw provider response, Debug or serialization implementation.
#[derive(Clone)]
pub struct DirectoryMember {
    pub user_id: String,
    pub display_name: String,
    pub eligible: bool,
    pub deleted: bool,
    pub bot_id: Option<String>,
}

/// Produced by the trusted source after complete traversal, never deserialized
/// from an HTTP/configuration assertion that a directory is complete.
#[derive(Clone)]
pub struct DirectorySnapshot {
    scope: WorkspaceDirectoryScope,
    legacy_target: Option<DirectoryScope>,
    workspace_name: Option<String>,
    account_kinds: Option<Vec<(String, DirectoryAccountKind)>>,
    members: Vec<DirectoryMember>,
    observed_at: DateTime<Utc>,
    pages: u32,
}

impl DirectorySnapshot {
    /// Trusted complete source only. In addition to auth/team/name and complete
    /// pagination, every entry must be classified from explicit account flags.
    /// Neither this type nor its completeness is deserializable from settings.
    pub fn for_verified_accounts(
        scope: WorkspaceDirectoryScope,
        legacy_target: Option<DirectoryScope>,
        workspace_name: String,
        members: Vec<DirectoryMember>,
        account_kinds: Vec<(String, DirectoryAccountKind)>,
        observed_at: DateTime<Utc>,
        pages: u32,
    ) -> Result<Self, DirectoryError> {
        validate_workspace_name(&workspace_name)?;
        if let Some(target) = &legacy_target {
            target.validate()?;
            if target.workspace_scope() != scope {
                return Err(DirectoryError::Rejected);
            }
        }
        if account_kinds.len() != members.len() {
            return Err(DirectoryError::Incomplete);
        }
        let kinds: std::collections::BTreeMap<_, _> = account_kinds.iter().cloned().collect();
        if kinds.len() != account_kinds.len()
            || members.iter().any(|member| {
                kinds.get(&member.user_id).is_none_or(|kind| {
                    member.eligible != (*kind == DirectoryAccountKind::Personal)
                        || *kind == DirectoryAccountKind::Absent
                })
            })
        {
            return Err(DirectoryError::Incomplete);
        }
        let mut snapshot = Self::checked(
            scope,
            legacy_target,
            Some(workspace_name),
            members,
            observed_at,
            pages,
        )?;
        snapshot.account_kinds = Some(account_kinds);
        Ok(snapshot)
    }
    /// The source must establish team/bot identity, explicit personal-account
    /// flags and complete pagination before invoking this constructor. The
    /// observation time is acquisition START, not publication time. The store
    /// additionally rejects stale/reordered evidence and expired freshness.
    pub fn new(
        scope: DirectoryScope,
        members: Vec<DirectoryMember>,
        observed_at: DateTime<Utc>,
        pages: u32,
    ) -> Result<Self, DirectoryError> {
        scope.validate()?;
        Self::checked(
            scope.workspace_scope(),
            Some(scope),
            None,
            members,
            observed_at,
            pages,
        )
    }

    /// Trusted source constructor. The name must come from matching auth.test,
    /// never settings, a member profile, or a deserialized completeness assertion.
    pub fn for_workspace(
        scope: WorkspaceDirectoryScope,
        workspace_name: String,
        members: Vec<DirectoryMember>,
        observed_at: DateTime<Utc>,
        pages: u32,
    ) -> Result<Self, DirectoryError> {
        validate_workspace_name(&workspace_name)?;
        Self::checked(
            scope,
            None,
            Some(workspace_name),
            members,
            observed_at,
            pages,
        )
    }

    pub fn for_legacy_target(
        target: DirectoryScope,
        workspace_name: String,
        members: Vec<DirectoryMember>,
        observed_at: DateTime<Utc>,
        pages: u32,
    ) -> Result<Self, DirectoryError> {
        target.validate()?;
        validate_workspace_name(&workspace_name)?;
        Self::checked(
            target.workspace_scope(),
            Some(target),
            Some(workspace_name),
            members,
            observed_at,
            pages,
        )
    }

    fn checked(
        scope: WorkspaceDirectoryScope,
        legacy_target: Option<DirectoryScope>,
        workspace_name: Option<String>,
        members: Vec<DirectoryMember>,
        observed_at: DateTime<Utc>,
        pages: u32,
    ) -> Result<Self, DirectoryError> {
        scope.validate()?;
        if observed_at.timestamp() <= 0 || observed_at > Utc::now() {
            return Err(DirectoryError::Rejected);
        }
        if pages == 0 {
            return Err(DirectoryError::Incomplete);
        }
        if pages > MAX_DIRECTORY_PAGES || members.len() > MAX_DIRECTORY_MEMBERS {
            return Err(DirectoryError::Capacity);
        }
        let mut users = BTreeSet::new();
        let mut eligible = 0;
        for member in &members {
            if !valid_slack_id(&member.user_id, b"UW")
                || !users.insert(&member.user_id)
                || member.display_name.trim() != member.display_name
                || member.display_name.chars().count() > MAX_DIRECTORY_NAME_CHARS
                || member.display_name.chars().any(forbidden_name_character)
                || member
                    .bot_id
                    .as_deref()
                    .is_some_and(|id| !valid_slack_id(id, b"B"))
                || (member.eligible
                    && (member.deleted || member.bot_id.is_some() || member.user_id == "USLACKBOT"))
            {
                return Err(DirectoryError::Incomplete);
            }
            eligible += usize::from(member.eligible);
        }
        if eligible > MAX_MEMBERSHIP_VIEWERS {
            return Err(DirectoryError::Capacity);
        }
        Ok(Self {
            scope,
            legacy_target,
            workspace_name,
            account_kinds: None,
            members,
            observed_at,
            pages,
        })
    }

    pub fn scope(&self) -> &WorkspaceDirectoryScope {
        &self.scope
    }

    pub fn legacy_target(&self) -> Option<&DirectoryScope> {
        self.legacy_target.as_ref()
    }

    pub fn workspace_name(&self) -> Option<&str> {
        self.workspace_name.as_deref()
    }

    pub fn account_kinds(&self) -> Option<&[(String, DirectoryAccountKind)]> {
        self.account_kinds.as_deref()
    }

    pub fn members(&self) -> &[DirectoryMember] {
        &self.members
    }

    pub fn observed_at(&self) -> DateTime<Utc> {
        self.observed_at
    }

    pub fn pages(&self) -> u32 {
        self.pages
    }
}

fn forbidden_name_character(character: char) -> bool {
    character.is_control()
        || matches!(character, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// Reject rather than sanitize a workspace identity into a different name.
pub fn validate_workspace_name(value: &str) -> Result<(), DirectoryError> {
    if value.is_empty()
        || value.trim() != value
        || value.chars().count() > MAX_DIRECTORY_NAME_CHARS
        || value.chars().any(forbidden_name_character)
    {
        return Err(DirectoryError::Incomplete);
    }
    Ok(())
}

/// Bounded plain display metadata. Missing names remain empty; callers must not
/// fill them from email. This is not HTML escaping: UIs still render as text.
pub fn sanitize_directory_name(value: &str) -> String {
    let cleaned: String = value
        .chars()
        .filter(|character| !forbidden_name_character(*character))
        .collect();
    cleaned
        .trim()
        .chars()
        .take(MAX_DIRECTORY_NAME_CHARS)
        .collect::<String>()
        .trim_end()
        .to_owned()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum DirectoryError {
    #[error("directory_configuration_invalid")]
    Configuration,
    #[error("directory_rejected")]
    Rejected,
    #[error("directory_unavailable")]
    Unavailable,
    #[error("directory_incomplete")]
    Incomplete,
    #[error("directory_rate_limited")]
    RateLimited { retry_after_seconds: u32 },
    #[error("directory_capacity_exceeded")]
    Capacity,
    #[error("directory_retry_blocked")]
    Blocked,
}

#[async_trait]
pub trait DirectorySource: Send + Sync {
    async fn acquire(&self, scope: &DirectoryScope) -> Result<DirectorySnapshot, DirectoryError>;
    async fn acquire_workspace(
        &self,
        _scope: &WorkspaceDirectoryScope,
    ) -> Result<DirectorySnapshot, DirectoryError> {
        Err(DirectoryError::Configuration)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope() -> DirectoryScope {
        DirectoryScope {
            workspace_id: Uuid::from_u128(1),
            team_id: "TSYNTHETIC".into(),
            channel_id: Uuid::from_u128(2),
            channel_slack_id: "CSYNTHETIC".into(),
        }
    }

    fn member(index: usize) -> DirectoryMember {
        DirectoryMember {
            user_id: format!("USYN{index}"),
            display_name: "合成利用者".into(),
            eligible: true,
            deleted: false,
            bot_id: None,
        }
    }

    #[test]
    fn snapshot_checks_capacity_and_contradictions() {
        let members: Vec<_> = (0..MAX_MEMBERSHIP_VIEWERS).map(member).collect();
        assert!(DirectorySnapshot::new(scope(), members.clone(), Utc::now(), 6).is_ok());
        let mut overflow = members;
        overflow.push(member(MAX_MEMBERSHIP_VIEWERS));
        assert!(matches!(
            DirectorySnapshot::new(scope(), overflow, Utc::now(), 6),
            Err(DirectoryError::Capacity)
        ));
        let mut deleted = member(1);
        deleted.deleted = true;
        for invalid in [vec![member(1), member(1)], vec![deleted]] {
            assert!(matches!(
                DirectorySnapshot::new(scope(), invalid, Utc::now(), 1),
                Err(DirectoryError::Incomplete)
            ));
        }
    }

    #[test]
    fn scope_timestamp_and_name_boundaries() {
        let mut invalid = scope();
        invalid.channel_slack_id = "DSYNTHETIC".into();
        assert_eq!(invalid.validate(), Err(DirectoryError::Configuration));
        assert!(matches!(
            DirectorySnapshot::new(
                scope(),
                vec![],
                Utc::now() + chrono::TimeDelta::seconds(60),
                1
            ),
            Err(DirectoryError::Rejected)
        ));
        assert!(matches!(
            DirectorySnapshot::new(scope(), vec![], Utc::now(), 0),
            Err(DirectoryError::Incomplete)
        ));
        assert_eq!(
            sanitize_directory_name("  合成\n\0\u{202e}名前  "),
            "合成名前"
        );
        assert_eq!(
            sanitize_directory_name(&"名".repeat(300)).chars().count(),
            256
        );
        let mut document = serde_json::to_value(scope()).unwrap();
        document["unrecognized"] = true.into();
        assert!(serde_json::from_value::<DirectoryScope>(document).is_err());
    }

    #[test]
    fn workspace_identity_and_target_list_are_separate_bounded_contracts() {
        let workspace = scope().workspace_scope();
        assert!(workspace.validate_targets(&[]).is_ok());
        let targets: Vec<_> = (0..MAX_DIRECTORY_TARGETS)
            .map(|index| DirectoryScope {
                channel_id: Uuid::from_u128(index as u128 + 10),
                channel_slack_id: format!("CTARGET{index}"),
                ..scope()
            })
            .collect();
        assert!(workspace.validate_targets(&targets).is_ok());
        let mut too_many = targets.clone();
        too_many.push(scope());
        assert_eq!(
            workspace.validate_targets(&too_many),
            Err(DirectoryError::Configuration)
        );
        assert_eq!(
            workspace.validate_targets(&[scope(), scope()]),
            Err(DirectoryError::Configuration)
        );
        let named = DirectorySnapshot::for_workspace(
            workspace.clone(),
            "合成workspace".into(),
            vec![],
            Utc::now(),
            1,
        )
        .unwrap();
        assert!(named.scope() == &workspace);
        assert!(named.legacy_target().is_none());
        assert_eq!(named.workspace_name(), Some("合成workspace"));
        for name in ["", " name", "name ", "name\n", "name\u{202e}"] {
            assert_eq!(
                validate_workspace_name(name),
                Err(DirectoryError::Incomplete)
            );
        }
        assert!(validate_workspace_name(&"名".repeat(257)).is_err());
    }
}
