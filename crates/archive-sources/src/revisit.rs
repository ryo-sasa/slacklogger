//! Re-reading pages of messages the archive may already hold.
//!
//! An edit keeps a message's `ts` and moves `edited.ts`.  Slack can replace
//! an attachment's content, such as a canvas, without a new version.  A re-read
//! stores only records that are new, whose version is newer than the stored
//! one, or whose attachment metadata differs under the stored version, so an
//! unchanged record, or one that differs in another way without a new version,
//! never reaches the store.

use std::collections::HashMap;

use archive_core::{SlackTs, StoredMessage};
use serde_json::Value;

use crate::parser::record_files;

/// A page rewritten to hold only what changed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangedRecords {
    /// The same response object with `messages` replaced.
    pub payload: Vec<u8>,
    /// Stored records whose version moved forward.
    pub newer: u64,
    /// Records that are not stored.
    pub missing: u64,
    /// Records of the stored version with other attachment metadata.
    pub files_changed: u64,
}

fn page_object(input: &[u8]) -> Option<serde_json::Map<String, Value>> {
    match serde_json::from_slice(input).ok()? {
        Value::Object(object) if object.get("messages").is_some_and(Value::is_array) => {
            Some(object)
        }
        _ => None,
    }
}

fn record_ts(record: &Value) -> Option<SlackTs> {
    SlackTs::parse(record.get("ts")?.as_str()?).ok()
}

/// `edited.ts` when the record was edited, otherwise `ts`.  An unreadable
/// `edited.ts` counts as unedited; the parser holds such a record if it is
/// kept for another reason.
fn record_version(record: &Value, ts: &SlackTs) -> i64 {
    record
        .get("edited")
        .and_then(|edited| edited.get("ts"))
        .and_then(Value::as_str)
        .and_then(|value| SlackTs::parse(value).ok())
        .map_or(ts.micros(), |edited| edited.micros())
}

/// The `ts` of every message record on a page, to look up what is stored.
/// `None` when the input is not a Slack message page.
pub fn page_message_timestamps(input: &[u8]) -> Option<Vec<String>> {
    let object = page_object(input)?;
    Some(
        object
            .get("messages")?
            .as_array()?
            .iter()
            .filter_map(record_ts)
            .map(|ts| ts.as_str().to_owned())
            .collect(),
    )
}

/// The oldest and newest message `ts` on a page.  Re-reads page by time
/// instead of by cursor, so a continued scan never depends on a Slack cursor
/// that may have expired.
pub fn page_ts_bounds(input: &[u8]) -> Option<(SlackTs, SlackTs)> {
    let object = page_object(input)?;
    let mut timestamps = object
        .get("messages")?
        .as_array()?
        .iter()
        .filter_map(record_ts);
    let first = timestamps.next()?;
    Some(timestamps.fold((first.clone(), first), |(low, high), ts| {
        let low = if ts < low { ts.clone() } else { low };
        let high = if ts > high { ts } else { high };
        (low, high)
    }))
}

/// Whether the record gives a stored attachment another name, MIME type or
/// size.  A value the record does not carry is not a difference.
fn files_differ(record: &Value, stored: &StoredMessage) -> bool {
    record_files(record).iter().any(|file| {
        stored.files.iter().any(|kept| {
            kept.slack_file_id == file.slack_file_id
                && (kept.name != file.name
                    || (file.mime_type.is_some() && kept.mime_type != file.mime_type)
                    || (file.size.is_some() && kept.size != file.size))
        })
    })
}

/// Keep the records that are not stored, whose version is newer than the stored
/// one, or whose attachment metadata differs under the stored version.
/// `stored` maps a message `ts` to what is stored.  A deleted-parent
/// placeholder never replaces a stored message, so it is dropped when the
/// message is already stored.  Records without a readable `ts` are dropped.
pub fn changed_records_page(
    input: &[u8],
    stored: &HashMap<String, StoredMessage>,
) -> Option<ChangedRecords> {
    let mut object = page_object(input)?;
    let Value::Array(records) = object.remove("messages")? else {
        return None;
    };
    let mut newer = 0_u64;
    let mut missing = 0_u64;
    let mut files_changed = 0_u64;
    let kept: Vec<Value> = records
        .into_iter()
        .filter(|record| {
            let Some(ts) = record_ts(record) else {
                return false;
            };
            match stored.get(ts.as_str()) {
                None => {
                    missing += 1;
                    true
                }
                Some(message) => {
                    if record.get("subtype").and_then(Value::as_str) == Some("tombstone") {
                        return false;
                    }
                    let version = record_version(record, &ts);
                    let moved = version > message.version_micros;
                    let refiled =
                        version == message.version_micros && files_differ(record, message);
                    newer += u64::from(moved);
                    files_changed += u64::from(refiled);
                    moved || refiled
                }
            }
        })
        .collect();
    object.insert("messages".to_owned(), Value::Array(kept));
    Some(ChangedRecords {
        payload: serde_json::to_vec(&Value::Object(object)).ok()?,
        newer,
        missing,
        files_changed,
    })
}

#[cfg(test)]
mod tests {
    use archive_core::FileInput;

    use super::*;

    const PAGE: &[u8] = br#"{"ok":true,"has_more":true,"messages":[
        {"type":"message","user":"U_SYN","text":"unchanged","ts":"1700000000.000001"},
        {"type":"message","user":"U_SYN","text":"edited later","ts":"1700000000.000002","edited":{"user":"U_SYN","ts":"1700000500.000000"}},
        {"type":"message","user":"U_SYN","text":"edit already stored","ts":"1700000000.000003","edited":{"user":"U_SYN","ts":"1700000400.000000"}},
        {"type":"message","user":"U_SYN","text":"not stored","ts":"1700000000.000004"},
        {"type":"message","subtype":"tombstone","user":"U_SYN","text":"gone","ts":"1700000000.000005","thread_ts":"1700000000.000005"},
        {"type":"message","subtype":"tombstone","user":"U_SYN","text":"gone","ts":"1700000000.000006","thread_ts":"1700000000.000006"},
        {"type":"message","user":"U_SYN","text":"no ts"}
    ]}"#;

    fn micros(value: &str) -> i64 {
        SlackTs::parse(value).unwrap().micros()
    }

    fn message(version: &str) -> StoredMessage {
        StoredMessage {
            version_micros: micros(version),
            files: Vec::new(),
        }
    }

    fn stored() -> HashMap<String, StoredMessage> {
        [
            ("1700000000.000001", "1700000000.000001"),
            ("1700000000.000002", "1700000000.000002"),
            ("1700000000.000003", "1700000400.000000"),
            ("1700000000.000005", "1699999999.000000"),
        ]
        .into_iter()
        .map(|(ts, version)| (ts.to_owned(), message(version)))
        .collect()
    }

    fn texts(page: &[u8]) -> Vec<String> {
        let value: Value = serde_json::from_slice(page).unwrap();
        value["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|record| record["ts"].as_str().unwrap().to_owned())
            .collect()
    }

    #[test]
    fn keeps_only_new_records_and_newer_versions() {
        let changed = changed_records_page(PAGE, &stored()).unwrap();
        assert_eq!(
            texts(&changed.payload),
            [
                "1700000000.000002",
                "1700000000.000004",
                // A placeholder for a parent that is not stored is kept.
                "1700000000.000006",
            ]
        );
        assert_eq!((changed.newer, changed.missing), (1, 2));
        let value: Value = serde_json::from_slice(&changed.payload).unwrap();
        assert_eq!(value["ok"], true);
        assert_eq!(value["has_more"], true);
    }

    #[test]
    fn an_older_or_equal_version_is_dropped() {
        let mut stored = stored();
        stored.insert("1700000000.000002".to_owned(), message("1700000900.000000"));
        stored.insert("1700000000.000004".to_owned(), message("1700000000.000004"));
        stored.insert("1700000000.000006".to_owned(), message("1700000000.000006"));
        let changed = changed_records_page(PAGE, &stored).unwrap();
        assert!(texts(&changed.payload).is_empty());
        assert_eq!((changed.newer, changed.missing), (0, 0));
    }

    #[test]
    fn keeps_a_stored_version_whose_attachment_metadata_differs() {
        let kept = |id: &str, name: &str, mime: &str, size: i64| FileInput {
            slack_file_id: id.to_owned(),
            name: name.to_owned(),
            mime_type: Some(mime.to_owned()),
            size: Some(size),
        };
        let page = |files: &str| {
            format!(
                r#"{{"ok":true,"messages":[{{"type":"message","user":"U_SYN","text":"x","ts":"1700000000.000001",{files}}}]}}"#
            )
            .into_bytes()
        };
        let stored: HashMap<String, StoredMessage> = [(
            "1700000000.000001".to_owned(),
            StoredMessage {
                version_micros: micros("1700000000.000001"),
                files: vec![kept("F1", "a.txt", "text/plain", 3)],
            },
        )]
        .into();
        let changed = |files: &str| {
            let changed = changed_records_page(&page(files), &stored).unwrap();
            assert_eq!((changed.newer, changed.missing), (0, 0));
            changed.files_changed
        };
        for files in [
            r#""files":[{"id":"F1","name":"a.txt","mimetype":"text/plain","size":4}]"#,
            r#""files":[{"id":"F1","name":"b.txt","mimetype":"text/plain","size":3}]"#,
            r#""files":[{"id":"F1","name":"a.txt","mimetype":"text/csv","size":3}]"#,
            r#""file":{"id":"F1","name":"a.txt","mimetype":"text/plain","size":4}"#,
        ] {
            assert_eq!(changed(files), 1, "{files}");
        }
        for files in [
            // The stored copy.
            r#""files":[{"id":"F1","name":"a.txt","mimetype":"text/plain","size":3}]"#,
            // Values the record does not carry.
            r#""files":[{"id":"F1","name":"a.txt"}]"#,
            // Not served with its metadata.
            r#""files":[{"id":"F1","mode":"tombstone"}]"#,
            r#""files":[{"id":"F1","name":"b.txt","size":4,"is_deleted":true}]"#,
            // A file the stored message does not link.
            r#""files":[{"id":"F9","name":"b.txt","size":4}]"#,
            // Unreadable attachments.
            r#""files":[{"id":"F1","name":"a.txt","size":"4"}]"#,
        ] {
            assert_eq!(changed(files), 0, "{files}");
        }
        // An older copy of an edited message never replaces its metadata.
        let edited: HashMap<String, StoredMessage> = [(
            "1700000000.000001".to_owned(),
            StoredMessage {
                version_micros: micros("1700000900.000000"),
                files: vec![kept("F1", "a.txt", "text/plain", 3)],
            },
        )]
        .into();
        let result = changed_records_page(
            &page(r#""files":[{"id":"F1","name":"a.txt","size":4}]"#),
            &edited,
        )
        .unwrap();
        assert!(texts(&result.payload).is_empty());
        assert_eq!(result.files_changed, 0);
    }

    #[test]
    fn lists_timestamps_and_bounds() {
        assert_eq!(page_message_timestamps(PAGE).unwrap().len(), 6);
        let (low, high) = page_ts_bounds(PAGE).unwrap();
        assert_eq!(low.as_str(), "1700000000.000001");
        assert_eq!(high.as_str(), "1700000000.000006");
        assert!(page_ts_bounds(br#"{"ok":true,"messages":[]}"#).is_none());
        assert!(page_message_timestamps(br#"{"ok":true}"#).is_none());
        assert!(changed_records_page(b"not json", &stored()).is_none());
    }
}
