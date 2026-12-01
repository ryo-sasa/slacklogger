//! Display names for the Slack users that one authorized response refers to.
//!
//! Only messages already returned to the caller are inspected, so a name can
//! never be looked up for a user who is not referenced by a visible message.
//! Priority per user: current `slack_users` name, then the legacy export name
//! for the same workspace, then no entry (the viewer keeps its unresolved
//! label). Deleted and bot accounts are not excluded from name resolution.

use archive_core::{
    ArchiveError, Message, UserNames,
    mentions::{MAX_RESPONSE_USER_IDS, is_slack_user_id, mention_user_ids},
};
use sqlx::Row;
use std::collections::{BTreeMap, HashSet};
use uuid::Uuid;

use crate::store::PgStore;

pub(crate) struct ResolvedUserNames {
    pub(crate) names: UserNames,
    pub(crate) truncated: bool,
}

impl PgStore {
    /// One query for the whole response, bound by workspace and an array of IDs.
    pub(crate) async fn resolve_user_names<'a>(
        &self,
        workspace_id: Uuid,
        messages: impl IntoIterator<Item = &'a Message>,
    ) -> Result<ResolvedUserNames, ArchiveError> {
        let (ids, truncated) = response_user_ids(messages);
        if ids.is_empty() {
            return Ok(ResolvedUserNames {
                names: BTreeMap::new(),
                truncated,
            });
        }
        let rows = sqlx::query(
            "SELECT ids.slack_user_id, su.display_name AS current_name, lp.display_name AS legacy_name
             FROM unnest($2::text[]) AS ids(slack_user_id)
             LEFT JOIN slack_users su
               ON su.workspace_id = $1 AND su.slack_user_id = ids.slack_user_id
             LEFT JOIN legacy_user_profiles lp
               ON lp.workspace_id = $1 AND lp.slack_user_id = ids.slack_user_id",
        )
        .bind(workspace_id)
        .bind(&ids)
        .fetch_all(self.pool())
        .await
        .map_err(|_| ArchiveError::Unavailable)?;
        let mut names = BTreeMap::new();
        for row in rows {
            let id: String = row
                .try_get("slack_user_id")
                .map_err(|_| ArchiveError::Unavailable)?;
            let current: Option<String> = row
                .try_get("current_name")
                .map_err(|_| ArchiveError::Unavailable)?;
            let legacy: Option<String> = row
                .try_get("legacy_name")
                .map_err(|_| ArchiveError::Unavailable)?;
            if let Some(name) = preferred_name(current.as_deref(), legacy.as_deref()) {
                names.insert(id, name);
            }
        }
        Ok(ResolvedUserNames { names, truncated })
    }
}

/// Distinct user IDs from message authors and `slack_mrkdwn` mentions, then
/// from reactions, in order of first appearance, capped at
/// `MAX_RESPONSE_USER_IDS`. The flag is true when at least one further distinct
/// ID was dropped.
fn response_user_ids<'a>(messages: impl IntoIterator<Item = &'a Message>) -> (Vec<String>, bool) {
    let mut candidates = Vec::new();
    let mut reactors = Vec::new();
    for message in messages {
        if is_slack_user_id(&message.author.slack_user_id) {
            candidates.push(message.author.slack_user_id.clone());
        }
        if message.body.format == "slack_mrkdwn" {
            candidates.extend(mention_user_ids(&message.body.text));
        }
        reactors.extend(
            message
                .reactions
                .iter()
                .flat_map(|reaction| &reaction.users)
                .filter(|id| is_slack_user_id(id))
                .cloned(),
        );
    }
    let mut seen = HashSet::new();
    let mut ids = Vec::new();
    for id in candidates.into_iter().chain(reactors) {
        if seen.contains(&id) {
            continue;
        }
        if ids.len() == MAX_RESPONSE_USER_IDS {
            return (ids, true);
        }
        seen.insert(id.clone());
        ids.push(id);
    }
    (ids, false)
}

/// The current name wins when it is non-blank; otherwise the legacy name.
fn preferred_name(current: Option<&str>, legacy: Option<&str>) -> Option<String> {
    [current, legacy]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|name| !name.is_empty())
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use archive_core::{Author, MessageBody, MessageSource, Reaction, ThreadInfo};

    #[test]
    fn reaction_users_follow_authors_and_mentions() {
        let mut first = message("U00000001A", "slack_mrkdwn", "<@U00000002A>");
        first.reactions = vec![Reaction {
            name: "+1".to_owned(),
            count: 3,
            users: vec![
                "U00000003A".to_owned(),
                "U00000001A".to_owned(),
                "bad".to_owned(),
            ],
        }];
        let second = message("U00000004A", "slack_mrkdwn", "");
        let (ids, truncated) = response_user_ids([&first, &second]);
        assert_eq!(
            ids,
            ["U00000001A", "U00000002A", "U00000004A", "U00000003A"]
        );
        assert!(!truncated);
    }

    fn message(author: &str, format: &str, text: &str) -> Message {
        Message {
            id: Uuid::from_u128(1),
            workspace_id: Uuid::from_u128(2),
            channel_id: Uuid::from_u128(3),
            source: MessageSource {
                team_id: "T_SYNTHETIC".to_owned(),
                channel_id: "C_SYNTHETIC".to_owned(),
                ts: "1700000000.000001".to_owned(),
                thread_ts: None,
            },
            author: Author {
                slack_user_id: author.to_owned(),
                display_name: None,
            },
            body: MessageBody {
                text: text.to_owned(),
                format: format.to_owned(),
            },
            thread: ThreadInfo {
                parent_missing: false,
                stored_reply_count: 0,
            },
            files: Vec::new(),
            reactions: Vec::new(),
            unresolved_files: Vec::new(),
            state: "visible".to_owned(),
            content_version: "synthetic".to_owned(),
        }
    }

    fn id(n: usize) -> String {
        format!("U{n:08}X")
    }

    #[test]
    fn ids_come_from_authors_and_slack_mrkdwn_mentions_in_order() {
        let messages = [
            message(
                "UAUTHOR001",
                "slack_mrkdwn",
                "<@UMENTION01|x> <@UAUTHOR001>",
            ),
            message("UBADAUTHOR_", "slack_mrkdwn", "<@UMENTION02>"),
            message("UPLAINAUTH1", "plain", "<@UNOTSCANNED>"),
        ];
        let (ids, truncated) = response_user_ids(&messages);
        assert!(!truncated);
        assert_eq!(
            ids,
            vec!["UAUTHOR001", "UMENTION01", "UMENTION02", "UPLAINAUTH1"]
        );
    }

    #[test]
    fn response_ids_are_capped_and_the_cap_is_reported() {
        let texts: Vec<String> = (0..MAX_RESPONSE_USER_IDS + 5)
            .map(|n| format!("<@{}>", id(n)))
            .collect();
        let messages: Vec<Message> = texts
            .iter()
            .map(|text| message("UAUTHOR001", "slack_mrkdwn", text))
            .collect();
        let (ids, truncated) = response_user_ids(&messages);
        assert!(truncated);
        assert_eq!(ids.len(), MAX_RESPONSE_USER_IDS);
        assert_eq!(ids[0], "UAUTHOR001");
    }

    #[test]
    fn exactly_the_cap_is_not_truncated() {
        let text: String = (0..MAX_RESPONSE_USER_IDS - 1)
            .map(|n| format!("<@{}>", id(n)))
            .collect();
        let messages = [message("UAUTHOR001", "slack_mrkdwn", &text)];
        let (ids, truncated) = response_user_ids(&messages);
        assert!(!truncated);
        assert_eq!(ids.len(), MAX_RESPONSE_USER_IDS);
    }

    #[test]
    fn response_json_adds_only_top_level_name_keys() {
        use archive_core::{MessagePage, ThreadResponse};
        let page = MessagePage {
            items: Vec::new(),
            next_cursor: None,
            user_names: BTreeMap::from([("UAUTHOR001".to_owned(), "表示名".to_owned())]),
            user_names_truncated: false,
            cutoff: None,
        };
        let value = serde_json::to_value(&page).expect("serialize page");
        let keys: Vec<&str> = value
            .as_object()
            .expect("object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys.len(), 4, "keys: {keys:?}");
        assert_eq!(value["user_names"]["UAUTHOR001"], "表示名");
        assert_eq!(value["user_names_truncated"], false);
        assert!(value["items"].is_array() && value["next_cursor"].is_null());
        // A response written before this field existed still parses.
        let legacy: MessagePage =
            serde_json::from_str(r#"{"items":[],"next_cursor":null}"#).expect("legacy page");
        assert!(legacy.user_names.is_empty() && !legacy.user_names_truncated);
        let thread: ThreadResponse = serde_json::from_str(
            r#"{"parent":null,"parent_missing":true,"replies":{"items":[],"next_cursor":null}}"#,
        )
        .expect("legacy thread");
        assert!(thread.user_names.is_empty());
    }

    #[test]
    fn current_name_has_priority_over_legacy_and_blank_values_fall_through() {
        assert_eq!(
            preferred_name(Some(" 現行 "), Some("旧")).as_deref(),
            Some("現行")
        );
        assert_eq!(
            preferred_name(Some("  "), Some(" 旧 ")).as_deref(),
            Some("旧")
        );
        assert_eq!(preferred_name(None, Some("旧")).as_deref(), Some("旧"));
        assert_eq!(preferred_name(Some(""), None), None);
        assert_eq!(preferred_name(None, None), None);
    }
}
