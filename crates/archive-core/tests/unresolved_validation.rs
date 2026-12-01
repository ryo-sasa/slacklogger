use archive_core::{
    AttachmentLineage, Change, FileInput, Message, UnresolvedFileInput, UnresolvedFileMetadata,
    UnresolvedFileReason,
};
use serde_json::json;
use uuid::Uuid;

fn reference(id: &str, attachment_index: u64) -> UnresolvedFileInput {
    UnresolvedFileInput {
        slack_file_id: id.to_owned(),
        name: None,
        mime_type: None,
        size: None,
        reason: UnresolvedFileReason::MetadataMissing,
        lineage: AttachmentLineage {
            source_file_sha256: "a".repeat(64),
            record_index: 2,
            attachment_index,
            parser_revision: "synthetic-v3".to_owned(),
        },
    }
}

fn change(files: Vec<FileInput>, unresolved_files: Vec<UnresolvedFileInput>) -> Change {
    Change::Upsert {
        text: "synthetic body".to_owned(),
        author_id: "U_SYN".to_owned(),
        thread_ts: None,
        subtype: None,
        files,
        unresolved_files,
    }
}

#[test]
fn absent_metadata_stays_absent_but_supplied_bad_values_are_not_hidden() {
    let value = reference("F_SYN", 0);
    value.validate().unwrap();
    assert!(value.name.is_none());
    assert!(value.mime_type.is_none());
    assert!(value.size.is_none());
    for name in ["", "../name", " padded", "name\0"] {
        let mut invalid = value.clone();
        invalid.name = Some(name.to_owned());
        assert!(invalid.validate().is_err());
    }
    let mut invalid = value.clone();
    invalid.mime_type = Some(String::new());
    assert!(invalid.validate().is_err());
    let mut invalid = value;
    invalid.size = Some(-1);
    assert!(invalid.validate().is_err());
}

#[test]
fn combined_file_limits_and_duplicate_ids_apply_across_both_vectors() {
    let complete = FileInput {
        slack_file_id: "F_SYN".to_owned(),
        name: "synthetic.txt".to_owned(),
        mime_type: None,
        size: None,
    };
    assert!(
        change(vec![complete.clone()], vec![reference("F_SYN", 1)])
            .validate()
            .is_err()
    );
    let refs: Vec<_> = (0..256)
        .map(|index| reference(&format!("F_SYN_{index}"), index))
        .collect();
    change(Vec::new(), refs.clone()).validate().unwrap();
    assert!(change(vec![complete], refs).validate().is_err());
}

#[test]
fn one_snapshot_cannot_mix_source_rows_or_duplicate_attachment_coordinates() {
    let first = reference("F_ONE", 0);
    let second = reference("F_TWO", 1);
    change(Vec::new(), vec![first.clone(), second.clone()])
        .validate()
        .unwrap();
    for mutation in 0..4 {
        let mut invalid = second.clone();
        match mutation {
            0 => invalid.lineage.source_file_sha256 = "b".repeat(64),
            1 => invalid.lineage.record_index += 1,
            2 => invalid.lineage.parser_revision = "synthetic-other".to_owned(),
            _ => invalid.lineage.attachment_index = 0,
        }
        assert!(
            change(Vec::new(), vec![first.clone(), invalid])
                .validate()
                .is_err()
        );
    }
}

#[test]
fn old_api_messages_remain_compatible_and_unresolved_metadata_is_not_a_download() {
    let original = json!({
        "id": Uuid::from_u128(1), "workspace_id": Uuid::from_u128(2),
        "channel_id": Uuid::from_u128(3),
        "source": {"team_id":"T_SYN", "channel_id":"C_SYN", "ts":"1.000000", "thread_ts":null},
        "author": {"slack_user_id":"U_SYN", "display_name":null},
        "body": {"text":"synthetic body", "format":"slack_mrkdwn"},
        "thread": {"parent_missing":false, "stored_reply_count":0},
        "files": [], "state":"visible", "content_version":"1.000000"
    });
    let mut message: Message = serde_json::from_value(original.clone()).unwrap();
    assert!(message.unresolved_files.is_empty());
    assert_eq!(serde_json::to_value(&message).unwrap(), original);
    message.unresolved_files.push(UnresolvedFileMetadata {
        id: Uuid::from_u128(4),
        slack_file_id: "F_SYN".to_owned(),
        name: None,
        mime_type: None,
        size: None,
        reason: UnresolvedFileReason::MetadataMissing,
        availability: None,
    });
    let encoded = serde_json::to_value(message).unwrap();
    assert_eq!(encoded["unresolved_files"][0]["name"], json!(null));
    assert_eq!(
        encoded["unresolved_files"][0]["reason"],
        json!("metadata_missing")
    );
    for key in [
        "url",
        "url_private",
        "state",
        "lineage",
        "source_file_sha256",
    ] {
        assert!(encoded["unresolved_files"][0].get(key).is_none());
    }
    assert_eq!(encoded["files"], json!([]));
}
