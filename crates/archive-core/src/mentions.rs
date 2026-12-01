//! Strict extraction of Slack user mentions from stored `slack_mrkdwn` text.
//!
//! The grammar is the same as the browser renderer's user-mention rule:
//! `<@ID>` or `<@ID|display text>`, where ID is `[UW][A-Z0-9]{8,20}` and the
//! optional display text contains no `<`, `>` or newline. Subteam, channel,
//! date and special mentions (`<!...>`, `<#...>`) are not user IDs and are
//! ignored. The scan is a byte-level parser, not a regular-expression engine.

use std::collections::HashSet;

/// Upper bound on distinct user IDs returned for one response.
pub const MAX_RESPONSE_USER_IDS: usize = 500;

const ID_MIN_LEN: usize = 9;
const ID_MAX_LEN: usize = 21;

/// True when `value` is a Slack user ID: `U` or `W`, then 8 to 20 characters
/// from `A-Z` and `0-9`.
pub fn is_slack_user_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    (ID_MIN_LEN..=ID_MAX_LEN).contains(&bytes.len())
        && matches!(bytes[0], b'U' | b'W')
        && bytes[1..]
            .iter()
            .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
}

/// Distinct valid user IDs mentioned in `text`, in order of first appearance.
pub fn mention_user_ids(text: &str) -> Vec<String> {
    let bytes = text.as_bytes();
    let mut seen = HashSet::new();
    let mut ids = Vec::new();
    let mut index = 0;
    while index + 1 < bytes.len() {
        if bytes[index] != b'<' || bytes[index + 1] != b'@' {
            index += 1;
            continue;
        }
        match parse_mention(bytes, index + 2) {
            Some((id, next)) => {
                if seen.insert(id.clone()) {
                    ids.push(id);
                }
                index = next;
            }
            None => index += 2,
        }
    }
    ids
}

/// Mentions in `text` that address more than one person.
#[derive(Debug, Default, Eq, PartialEq)]
pub struct GroupMentions {
    /// `<!channel>`, `<!here>` or `<!everyone>`.
    pub broadcast: bool,
    /// `<!subteam^ID>`: a user group.
    pub user_group: bool,
}

/// The browser renderer's `<!...>` rules.  A broadcast may also carry a label.
pub fn group_mentions(text: &str) -> GroupMentions {
    let mut found = GroupMentions::default();
    let mut rest = text;
    while let Some(start) = rest.find("<!") {
        rest = &rest[start + 2..];
        let Some(end) = rest.find(['<', '>', '\n']) else {
            break;
        };
        if !rest[end..].starts_with('>') {
            continue;
        }
        let inside = &rest[..end];
        let name = inside.split_once('|').map_or(inside, |(name, _)| name);
        if matches!(name, "channel" | "here" | "everyone") {
            found.broadcast = true;
        } else if name.strip_prefix("subteam^").is_some_and(|id| {
            !id.is_empty()
                && id
                    .bytes()
                    .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
        }) {
            found.user_group = true;
        }
    }
    found
}

/// Parses `ID>` or `ID|...>` starting at `start`. Returns the ID and the index
/// after the closing `>`.
fn parse_mention(bytes: &[u8], start: usize) -> Option<(String, usize)> {
    let first = *bytes.get(start)?;
    if first != b'U' && first != b'W' {
        return None;
    }
    let mut end = start + 1;
    while end < bytes.len() && (bytes[end].is_ascii_uppercase() || bytes[end].is_ascii_digit()) {
        end += 1;
    }
    if !(ID_MIN_LEN..=ID_MAX_LEN).contains(&(end - start)) {
        return None;
    }
    // The ID bytes are ASCII, so this slice is on character boundaries.
    let id = std::str::from_utf8(&bytes[start..end]).ok()?.to_owned();
    match *bytes.get(end)? {
        b'>' => Some((id, end + 1)),
        b'|' => {
            let mut cursor = end + 1;
            while cursor < bytes.len() {
                match bytes[cursor] {
                    b'>' => return Some((id, cursor + 1)),
                    b'<' | b'\n' => return None,
                    _ => cursor += 1,
                }
            }
            None
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Shared with apps/slacklogger/web-ui/tests/static_contract_test.cjs. Keep
    // the two lists identical so the Rust and browser grammars cannot drift.
    const SHARED_CASES: &[(&str, &[&str])] = &[
        ("hello", &[]),
        ("<@UABCDEFGH>", &["UABCDEFGH"]),
        ("<@UABCDEFGH|Display Name>", &["UABCDEFGH"]),
        ("<@WABCDEFGH>", &["WABCDEFGH"]),
        ("<@UABCDEFG>", &[]),
        ("<@UABCDEFGHIJKLMNOPQRS>", &["UABCDEFGHIJKLMNOPQRS"]),
        ("<@UABCDEFGHIJKLMNOPQRST>", &["UABCDEFGHIJKLMNOPQRST"]),
        ("<@UABCDEFGHIJKLMNOPQRSTU>", &[]),
        ("<@uabcdefgh>", &[]),
        ("<@XABCDEFGH>", &[]),
        ("<@UABCDEFGH|multi\nline>", &[]),
        ("<@UABCDEFGH|<nested>>", &[]),
        ("<@UABCDEFGH", &[]),
        ("<@UABCDEFGH><@UABCDEFGH>", &["UABCDEFGH"]),
        (
            "<@UABCDEFGH> and <@UZYXWVUTS|x>",
            &["UABCDEFGH", "UZYXWVUTS"],
        ),
        ("<!subteam^SABCDEFGH|group>", &[]),
        (
            "<#CABCDEFGH|general> <!here> <!date^1700000000^{date}|x>",
            &[],
        ),
    ];

    #[test]
    fn shared_fixture_cases_match_the_browser_grammar() {
        for (text, expected) in SHARED_CASES {
            assert_eq!(mention_user_ids(text), *expected, "text: {text:?}");
        }
    }

    #[test]
    fn broadcasts_and_user_groups_are_told_apart() {
        let of = |text| {
            let found = group_mentions(text);
            (found.broadcast, found.user_group)
        };
        for text in ["<!channel>", "<!here> hi", "x <!everyone>", "<!here|@here>"] {
            assert_eq!(of(text), (true, false), "text: {text:?}");
        }
        for text in ["<!subteam^SABCDEFGH>", "<!subteam^SABCDEFGH|@team>"] {
            assert_eq!(of(text), (false, true), "text: {text:?}");
        }
        assert_eq!(of("<!subteam^S1> and <!channel>"), (true, true));
        for text in [
            "@channel in plain text",
            "&lt;!channel&gt;",
            "<!channels>",
            "<!date^1700000000^{date}|x>",
            "<!subteam^>",
            "<!subteam^abc>",
            "<!channel",
            "<!channel\n>",
            "<@UABCDEFGH> <#CABCDEFGH|here>",
            "<!",
        ] {
            assert_eq!(of(text), (false, false), "text: {text:?}");
        }
        assert_eq!(of("<!bad <!here>"), (true, false));
    }

    #[test]
    fn duplicates_are_removed_and_first_order_is_kept() {
        assert_eq!(
            mention_user_ids("<@UBBBBBBBB> <@UAAAAAAAA> <@UBBBBBBBB|again>"),
            vec!["UBBBBBBBB".to_owned(), "UAAAAAAAA".to_owned()]
        );
    }

    #[test]
    fn id_length_boundaries_are_exact() {
        assert!(is_slack_user_id("U12345678"));
        assert!(is_slack_user_id(&format!("U{}", "A".repeat(20))));
        assert!(!is_slack_user_id("U1234567"));
        assert!(!is_slack_user_id(&format!("U{}", "A".repeat(21))));
        assert!(!is_slack_user_id("X12345678"));
        assert!(!is_slack_user_id("U1234567_"));
        assert!(!is_slack_user_id(""));
    }

    #[test]
    fn overlong_run_before_pipe_or_close_is_not_a_mention() {
        let too_long = format!("<@U{}|name>", "A".repeat(21));
        assert_eq!(mention_user_ids(&too_long), Vec::<String>::new());
    }

    #[test]
    fn invalid_input_never_panics() {
        for text in [
            "<@",
            "<@U",
            "<@|",
            "<@U\u{3042}ABCDEFG>",
            "<@U|\u{3042}>",
            "@@<@",
        ] {
            assert_eq!(
                mention_user_ids(text),
                Vec::<String>::new(),
                "text: {text:?}"
            );
        }
    }
}
