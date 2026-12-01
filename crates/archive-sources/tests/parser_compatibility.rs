//! Synthetic compatibility guards; no database or network access.
use archive_core::{Change, SourceKind, UnresolvedFileReason};
use archive_sources::{
    DEFAULT_PARSER_REVISION, DELETED_PARENT_SUBTYPE, HoldReason, ImportMapping, ImportParser,
    ImportProvenance, OfflineImportOptions, PUBLIC_COLLECTOR_PARSER_REVISION,
    PUBLIC_COLLECTOR_PARSER_REVISION_V6, PUBLIC_COLLECTOR_PARSER_REVISION_V7,
    PUBLIC_COLLECTOR_PARSER_REVISION_V8, offline_import_identity,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

const SNAPSHOTS: &[&str] = &[
    "me_message",
    "file_share",
    "channel_join",
    "channel_leave",
    "channel_name",
    "channel_topic",
    "channel_purpose",
    "channel_archive",
    "channel_unarchive",
    "group_join",
    "group_leave",
    "group_name",
    "group_topic",
    "group_purpose",
    "group_archive",
    "group_unarchive",
    "channel_convert_to_public",
    "channel_convert_to_private",
];

fn mapping() -> ImportMapping {
    ImportMapping::single(Uuid::from_u128(1), Uuid::from_u128(2), "T_SYN", "C_SYN").unwrap()
}

fn file() -> Value {
    json!({"id":"F_SYN","name":"safe.txt","mimetype":"text/plain","size":3})
}

fn message(subtype: &str) -> Value {
    json!({"type":"message","subtype":subtype,"user":"U_SYN",
        "text":"SYNTHETIC_PRIVATE_TEXT","ts":"1700000000.000001","files":[file()]})
}

fn parse(rows: &[Value]) -> archive_sources::ImportBatch {
    ImportParser::default()
        .parse(
            &serde_json::to_vec(rows).unwrap(),
            &mapping(),
            SourceKind::Import,
            ImportProvenance::new("synthetic", "2026-10-02", SourceKind::Import).unwrap(),
        )
        .unwrap()
}

fn held(row: Value, reason: HoldReason) {
    let batch = parse(&[row]);
    assert!(batch.events.is_empty());
    assert_eq!(batch.held[0].reason, reason);
    assert!(!batch.report.coverage.complete);
    batch.metadata(&mapping()).unwrap();
}

#[test]
fn documented_snapshot_matrix_preserves_projection_and_requires_explicit_type() {
    for subtype in SNAPSHOTS {
        let row = message(subtype);
        let batch = parse(std::slice::from_ref(&row));
        assert!(batch.report.coverage.complete, "{subtype}");
        let Change::Upsert {
            subtype: actual,
            files,
            author_id,
            text,
            ..
        } = &batch.events[0].change
        else {
            panic!("snapshot")
        };
        assert_eq!(actual.as_deref(), Some(*subtype));
        assert_eq!(files.len(), 1);
        assert_eq!(author_id, "U_SYN");
        assert_eq!(text, "SYNTHETIC_PRIVATE_TEXT");
        let mut missing = row.clone();
        missing.as_object_mut().unwrap().remove("type");
        held(missing, HoldReason::UnsupportedShape);
        for hidden in [json!(true), json!(null), json!("false"), json!(0)] {
            let mut bad = row.clone();
            bad["hidden"] = hidden;
            held(bad, HoldReason::UnsupportedShape);
        }
    }
}

#[test]
fn all_scope_aliases_are_checked_including_nested_edits() {
    for key in ["team", "team_id", "channel", "channel_id"] {
        for value in [json!("OTHER"), json!(null), json!(42)] {
            let mut row = message("me_message");
            row["team"] = json!("T_SYN");
            row["team_id"] = json!("T_SYN");
            row["channel"] = json!("C_SYN");
            row["channel_id"] = json!("C_SYN");
            row[key] = value;
            held(row.clone(), HoldReason::DisallowedChannel);
            held(
                json!({"type":"message","subtype":"message_changed","message":row}),
                HoldReason::DisallowedChannel,
            );
        }
    }
    let mut bad = mapping();
    bad.allowed_channel_ids.clear();
    assert!(bad.validate().is_err());
    bad.allowed_channel_ids = vec!["C_OTHER".into()];
    assert!(bad.validate().is_err());
}

#[test]
fn edit_delete_semantics_and_nested_eligibility_are_preserved() {
    for subtype in SNAPSHOTS {
        let mut nested = message(subtype);
        nested["edited"] = json!({"ts":"1700000001.000001"});
        let batch = parse(&[json!({"type":"message","subtype":"message_changed",
            "hidden":true,"ts":"1900000000.000001","message":nested})]);
        assert_eq!(batch.events[0].source.ts.as_str(), "1700000000.000001");
        assert_eq!(batch.events[0].source_version.as_str(), "1700000001.000001");
    }
    for subtype in [
        "future",
        "message_replied",
        "message_changed",
        "message_deleted",
        "ekm_access_denied",
    ] {
        held(
            message(subtype),
            if matches!(subtype, "message_changed" | "message_deleted") {
                if subtype == "message_changed" {
                    HoldReason::UnsupportedShape
                } else {
                    HoldReason::MissingIdentifier
                }
            } else {
                HoldReason::UnknownSubtype
            },
        );
        held(
            json!({"type":"message","subtype":"message_changed","message":message(subtype)}),
            HoldReason::UnknownSubtype,
        );
    }
    let mut nested = message("bot_message");
    nested["hidden"] = json!(true);
    held(
        json!({"subtype":"message_changed","message":nested}),
        HoldReason::UnsupportedShape,
    );
    let batch = parse(&[json!({"subtype":"message_deleted","hidden":true,
        "deleted_ts":"1700000000.000001","event_ts":"1900000000.000001"})]);
    assert!(matches!(batch.events[0].change, Change::Delete));
    assert_eq!(batch.events[0].source_version.as_str(), "1700000000.000001");
    let ordinary = json!({"user":"U_SYN","text":"","ts":"1700000000.000001"});
    assert!(
        parse(&[
            ordinary.clone(),
            json!({"subtype":"message_changed","message":ordinary})
        ])
        .report
        .coverage
        .complete
    );
}

#[test]
fn historical_deletions_keep_birth_version_even_with_missing_invalid_or_conflicting_event_time() {
    assert_eq!(DEFAULT_PARSER_REVISION, "slack-standard-offline-v4");
    let rows = [
        json!({"subtype":"message_deleted","deleted_ts":"1700000000.000001"}),
        json!({"subtype":"message_deleted","deleted_ts":"1700000000.000001",
            "ts":null,"event_ts":"not-a-timestamp"}),
        json!({"subtype":"message_deleted","deleted_ts":"1700000000.000001",
            "ts":"1600000000.000001","event_ts":"1900000000.000001"}),
    ];
    let expected = parse(&rows);
    assert_eq!(expected.events.len(), rows.len());
    assert!(expected.held.is_empty());
    for revision in [
        "slack-standard-offline-v1",
        "slack-standard-offline-v2",
        "slack-standard-offline-v3",
        DEFAULT_PARSER_REVISION,
        // Existing constructor contracts allow custom audit revision labels.
        "synthetic-offline-parser-v2",
    ] {
        let parser = ImportParser::new(revision).unwrap();
        let batch = parser
            .parse(
                &serde_json::to_vec(&rows).unwrap(),
                &mapping(),
                SourceKind::Import,
                ImportProvenance::new("synthetic", "2026-10-02", SourceKind::Import).unwrap(),
            )
            .unwrap();
        assert_eq!(batch.events, expected.events);
        assert!(batch.held.is_empty());
        for event in &batch.events {
            assert!(matches!(event.change, Change::Delete));
            assert_eq!(event.source.ts, event.source_version);
            assert_eq!(event.source_version.as_str(), "1700000000.000001");
        }
        batch.metadata(&mapping()).unwrap();
        if revision == DEFAULT_PARSER_REVISION {
            assert_eq!(batch, expected);
        }
    }
}

#[test]
fn file_share_requires_nonempty_array_or_unambiguous_singular_file() {
    for files in [json!(null), json!([]), json!({}), json!("bad")] {
        let mut row = message("file_share");
        row["files"] = files;
        held(row, HoldReason::InvalidFileMetadata);
    }
    let mut missing = message("file_share");
    missing.as_object_mut().unwrap().remove("files");
    held(missing, HoldReason::InvalidFileMetadata);
    for subtype in ["file_share", "bot_message"] {
        let mut row = message(subtype);
        row["file"] = file();
        held(row.clone(), HoldReason::InvalidFileMetadata);
        row.as_object_mut().unwrap().remove("files");
        if subtype == "file_share" {
            assert!(parse(&[row]).report.coverage.complete);
        } else {
            held(row, HoldReason::InvalidFileMetadata);
        }
    }
}

#[test]
fn unavailable_and_incomplete_files_preserve_body_but_malformed_flags_hold() {
    let mut variants = vec![json!({"id":"F_SYN"}), json!({"id":"F_SYN","name":null})];
    for (key, value) in [
        ("mode", json!("file_access")),
        ("file_access", json!("check_file_info")),
    ] {
        let mut f = file();
        f[key] = value;
        variants.push(f);
    }
    for key in ["is_deleted", "is_tombstoned", "is_hidden_by_limit"] {
        for value in [json!(true), json!(null), json!(1), json!("false")] {
            let mut f = file();
            f[key] = value;
            variants.push(f);
        }
        let mut f = file();
        f[key] = json!(false);
        let mut row = message("file_share");
        row["files"] = json!([f]);
        assert!(parse(&[row]).report.coverage.complete);
    }
    for f in variants {
        let mut row = message("file_share");
        let malformed = ["is_deleted", "is_tombstoned", "is_hidden_by_limit"]
            .iter()
            .any(|key| f.get(key).is_some_and(|v| !v.is_boolean()));
        row["files"] = json!([f]);
        if malformed {
            held(row, HoldReason::InvalidFileMetadata);
        } else {
            let batch = parse(&[row]);
            assert_eq!(batch.events.len(), 1);
            assert_eq!(batch.report.coverage.attachments_unresolved, 1);
            assert!(!batch.report.coverage.complete);
        }
    }
    for mode in ["hosted", "external"] {
        let mut f = file();
        f["mode"] = json!(mode);
        f.as_object_mut().unwrap().remove("size");
        f["mimetype"] = json!(null);
        let mut row = message("file_share");
        row["files"] = json!([f]);
        assert!(parse(&[row]).report.coverage.complete);
    }
}

#[test]
#[ignore = "captured by unresolved_parser_is_silent"]
fn unresolved_silent_child() {
    let batch = parse(&[
        json!({"user":"U_SYN","text":"SYNTHETIC_SILENT_BODY","ts":"1700000000.000001","files":[{"id":"F_SYN"}]}),
    ]);
    assert_eq!(batch.events.len(), 1);
    batch.metadata(&mapping()).unwrap();
}

#[test]
fn unresolved_parser_is_silent() {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "unresolved_silent_child",
            "--ignored",
            "--nocapture",
            "--quiet",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(!stdout.contains("SYNTHETIC_SILENT_BODY"));
    assert!(!stdout.contains("F_SYN"));
    assert!(stdout.lines().all(|line| line.is_empty()
        || line == "."
        || line == "running 1 test"
        || line.starts_with("test result: ok.")));
}

#[test]
fn malicious_file_fields_and_missing_snapshot_values_fail_closed() {
    for name in [
        "../x",
        "a/b",
        "a\\b",
        ".",
        "..",
        "safe.txt ",
        " padded",
        "x\0",
        "x\u{0001}",
    ] {
        let mut f = file();
        f["name"] = json!(name);
        let mut row = message("file_share");
        row["files"] = json!([f]);
        held(row, HoldReason::InvalidFileMetadata);
    }
    for (key, values) in [
        ("name", vec![json!("x".repeat(257)), json!(42)]),
        ("mimetype", vec![json!(""), json!("x\0"), json!(42)]),
        (
            "size",
            vec![json!(-1), json!(1.5), json!("3"), json!(u64::MAX)],
        ),
    ] {
        for value in values {
            let mut f = file();
            f[key] = value;
            let mut row = message("file_share");
            row["files"] = json!([f]);
            held(row, HoldReason::InvalidFileMetadata);
        }
    }
    for id in ["", " F_SYN", "F SYN", "F\0", &"F".repeat(257)] {
        let mut f = file();
        f["id"] = json!(id);
        let mut row = message("file_share");
        row["files"] = json!([f]);
        held(row, HoldReason::MissingIdentifier);
    }
    let mut row = message("file_share");
    row["files"] = json!(vec![file(); 257]);
    held(row, HoldReason::InvalidFileMetadata);
    for (key, value, reason) in [
        ("ts", json!(1.5), HoldReason::InvalidTimestamp),
        ("user", json!(""), HoldReason::MissingIdentifier),
        ("text", json!(null), HoldReason::InvalidRecord),
        ("thread_ts", json!(42), HoldReason::InvalidTimestamp),
        ("edited", json!(false), HoldReason::InvalidTimestamp),
    ] {
        let mut row = message("me_message");
        row[key] = value;
        held(row, reason);
    }
}

#[test]
fn mixed_replay_retains_full_original_sha_ordinals_and_revision_scope() {
    let rows = vec![
        message("me_message"),
        message("future"),
        json!({"type":"message","subtype":"file_share","user":"U_SYN",
            "text":"SYNTHETIC_PRIVATE_TEXT","ts":"1700000000.000002",
            "files":[{"id":"F_SYN","name":null}]}),
        message("channel_archive"),
    ];
    let bytes = serde_json::to_vec(&rows).unwrap();
    let sha = format!("{:x}", Sha256::digest(&bytes));
    let batch = parse(&rows);
    assert_eq!(batch, parse(&rows));
    assert_eq!(batch.report.source_file_sha256, sha);
    assert_eq!(batch.report.parser_revision, "slack-standard-offline-v4");
    assert_eq!(batch.report.coverage.records_seen, 4);
    assert_eq!(batch.report.coverage.events_emitted, 3);
    assert_eq!(batch.report.coverage.records_held, 1);
    assert_eq!(
        batch
            .held
            .iter()
            .map(|h| h.record_index)
            .collect::<Vec<_>>(),
        vec![1]
    );
    assert_eq!(
        batch.report.event_ids,
        vec![
            format!("offline:{sha}:00000000"),
            format!("offline:{sha}:00000002"),
            format!("offline:{sha}:00000003")
        ]
    );
    let metadata = batch.metadata(&mapping()).unwrap();
    assert!(metadata.partial && !metadata.complete);
    let report = serde_json::to_string(&metadata).unwrap();
    assert!(!report.contains("SYNTHETIC_PRIVATE_TEXT"));
    assert!(!report.contains("safe.txt"));
    let identity = |parser: &ImportParser| {
        offline_import_identity(
            &bytes,
            parser,
            &mapping(),
            SourceKind::Import,
            OfflineImportOptions::default(),
        )
        .unwrap()
    };
    assert_ne!(
        identity(&ImportParser::default()).checkpoint_key,
        identity(&ImportParser::new("slack-standard-offline-v1").unwrap()).checkpoint_key
    );
    let old = ImportParser::new("slack-standard-offline-v1")
        .unwrap()
        .parse(
            &bytes,
            &mapping(),
            SourceKind::Import,
            ImportProvenance::new("other", "2099", SourceKind::Import).unwrap(),
        )
        .unwrap();
    // Explicit revision labels affect audit identity, never SHA/ordinal event IDs.
    assert_eq!(old.report.event_ids, batch.report.event_ids);
    assert_eq!(old.events[0].stable_hash(), batch.events[0].stable_hash());
    assert_ne!(old.events[1].stable_hash(), batch.events[1].stable_hash());
}

fn broadcast(subtype: &str) -> Value {
    let mut row = message(subtype);
    row["ts"] = json!("1700000000.000002");
    row["thread_ts"] = json!("1700000000.000001");
    row
}

#[test]
fn full_broadcasts_use_only_own_snapshot_and_validate_optional_root() {
    for subtype in ["thread_broadcast", "reply_broadcast"] {
        let mut row = broadcast(subtype);
        for root in [
            None,
            Some(json!({"type":"message","ts":"1700000000.000001",
            "thread_ts":"1700000000.000001","team":"T_SYN","team_id":"T_SYN",
            "channel":"C_SYN","channel_id":"C_SYN","text":"ROOT_NOT_REPLY",
            "user":"ROOT_NOT_AUTHOR","files":[{"id":"ROOT_NOT_FILE"}]})),
        ] {
            if let Some(root) = root {
                row["root"] = root;
            }
            row["edited"] = json!({"ts":"1700000001.000001"});
            let batch = parse(std::slice::from_ref(&row));
            assert!(batch.report.coverage.complete);
            let event = &batch.events[0];
            assert_eq!(event.source.ts.as_str(), "1700000000.000002");
            assert_eq!(event.source_version.as_str(), "1700000001.000001");
            let Change::Upsert {
                text,
                author_id,
                thread_ts,
                files,
                ..
            } = &event.change
            else {
                panic!()
            };
            assert_eq!(text, "SYNTHETIC_PRIVATE_TEXT");
            assert_eq!(author_id, "U_SYN");
            assert_eq!(thread_ts.as_ref().unwrap().as_str(), "1700000000.000001");
            assert_eq!(files[0].slack_file_id, "F_SYN");
            let changed =
                parse(&[json!({"type":"message","subtype":"message_changed","message":row})]);
            assert_eq!(changed.events[0].change, event.change);
        }
    }
}

#[test]
fn broadcast_reference_identity_and_root_contradictions_fail_closed() {
    for subtype in ["thread_broadcast", "reply_broadcast"] {
        for key in ["text", "user", "ts", "thread_ts", "type"] {
            let mut row = broadcast(subtype);
            row["root"] = json!({"type":"message","ts":"1700000000.000001","user":"U_ROOT","text":"NOT_A_REPLY"});
            row.as_object_mut().unwrap().remove(key);
            assert!(parse(&[row]).events.is_empty(), "{subtype}/{key}");
        }
        for (key, values) in [
            (
                "thread_ts",
                vec![
                    json!(null),
                    json!(42),
                    json!("1700000000.000002"),
                    json!("1700000000.000003"),
                    json!("01700000000.000001"),
                ],
            ),
            ("ts", vec![json!(null), json!(42), json!("1700000000.1")]),
            (
                "user",
                vec![json!(null), json!(42), json!(""), json!(" U_SYN")],
            ),
            ("hidden", vec![json!(true), json!(null), json!("false")]),
            (
                "edited",
                vec![
                    json!(false),
                    json!({"ts":42}),
                    json!({"ts":"1600000000.000001"}),
                ],
            ),
            (
                "root",
                vec![
                    json!(null),
                    json!([]),
                    json!({"ts":"1700000000.000001"}),
                    json!({"type":"message","ts":"1700000000.000002"}),
                    json!({"type":"message","ts":"1700000000.000001","thread_ts":"1700000000.000003"}),
                ],
            ),
        ] {
            for value in values {
                let mut row = broadcast(subtype);
                row[key] = value;
                assert!(parse(&[row]).events.is_empty(), "{subtype}/{key}");
            }
        }
        for key in ["team", "team_id", "channel", "channel_id"] {
            for nested in [false, true] {
                let mut row = broadcast(subtype);
                if nested {
                    row["root"] = json!({"type":"message","ts":"1700000000.000001"});
                    row["root"][key] = json!("OTHER");
                } else {
                    row[key] = json!("OTHER");
                }
                held(row, HoldReason::DisallowedChannel);
            }
        }
    }
    for subtype in ["slackbot_response", "tombstone", "other", "message_replied"] {
        held(message(subtype), HoldReason::UnknownSubtype);
    }
}

#[test]
fn singular_files_share_validation_and_exact_original_lineage() {
    for f in [
        file(),
        json!({"id":"F_SYN","title":"NOT_A_NAME"}),
        json!({"id":"F_SYN","is_deleted":true}),
        json!({"id":"F_SYN","mode":"tombstone"}),
        json!({"id":"F_SYN","is_hidden_by_limit":true}),
        json!({"id":"F_SYN","file_access":"check_file_info"}),
    ] {
        let mut row = message("file_share");
        row.as_object_mut().unwrap().remove("files");
        row["file"] = f;
        let rows = [message("future"), row.clone()];
        let batch = parse(&rows);
        assert_eq!(batch.events.len(), 1);
        let sha = format!("{:x}", Sha256::digest(serde_json::to_vec(&rows).unwrap()));
        assert_eq!(batch.events[0].event_id, format!("offline:{sha}:00000001"));
        let Change::Upsert {
            unresolved_files, ..
        } = &batch.events[0].change
        else {
            panic!()
        };
        for f in unresolved_files {
            assert_eq!(f.lineage.source_file_sha256, sha);
            assert_eq!(f.lineage.record_index, 1);
            assert_eq!(f.lineage.attachment_index, 0);
            assert_eq!(f.lineage.parser_revision, "slack-standard-offline-v4");
        }
        batch.metadata(&mapping()).unwrap();
        for collision in [json!(null), json!([]), json!([file()])] {
            row["files"] = collision;
            held(row.clone(), HoldReason::InvalidFileMetadata);
        }
    }
    for f in [
        json!(null),
        json!([]),
        json!(42),
        json!({"id":"F_SYN","name":42}),
        json!({"id":"F_SYN","name":"../x"}),
        json!({"id":"F_SYN","mimetype":42}),
        json!({"id":"F_SYN","size":-1}),
        json!({"id":"F_SYN","is_deleted":null}),
    ] {
        let mut row = message("file_share");
        row.as_object_mut().unwrap().remove("files");
        row["file"] = f;
        held(row, HoldReason::InvalidFileMetadata);
    }
}

#[test]
fn historical_revision_labels_do_not_opt_into_phase3_shapes() {
    let mut singular = message("file_share");
    singular.as_object_mut().unwrap().remove("files");
    singular["file"] = file();
    let rows = [
        broadcast("thread_broadcast"),
        broadcast("reply_broadcast"),
        message("channel_convert_to_public"),
        message("channel_convert_to_private"),
        singular,
    ];
    assert_eq!(parse(&rows).events.len(), 5);
    for revision in [
        "slack-standard-offline-v1",
        "slack-standard-offline-v2",
        "slack-standard-offline-v3",
    ] {
        let batch = ImportParser::new(revision)
            .unwrap()
            .parse(
                &serde_json::to_vec(&rows).unwrap(),
                &mapping(),
                SourceKind::Import,
                ImportProvenance::new("synthetic", "2026", SourceKind::Import).unwrap(),
            )
            .unwrap();
        assert_eq!(batch.held.len(), 5);
        assert!(batch.events.is_empty());
    }
}

#[test]
fn broadcast_root_controls_alias_types_and_author_fallback_do_not_bypass_holds() {
    for subtype in ["thread_broadcast", "reply_broadcast"] {
        for fields in [
            json!({"hidden":true}),
            json!({"subtype":"tombstone"}),
            json!({"subtype":"message_replied"}),
            json!({"subtype":"thread_broadcast"}),
            json!({"subtype":"reply_broadcast"}),
            json!({"type":"other"}),
        ] {
            let mut row = broadcast(subtype);
            let mut root = json!({"type":"message","ts":"1700000000.000001"});
            root.as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
            row["root"] = root;
            assert!(parse(&[row]).events.is_empty());
        }
        for key in ["team", "team_id", "channel", "channel_id"] {
            for value in [json!(null), json!(42)] {
                let mut row = broadcast(subtype);
                row["root"] = json!({"type":"message","ts":"1700000000.000001"});
                row["root"][key] = value;
                held(row, HoldReason::DisallowedChannel);
            }
        }
        let mut row = broadcast(subtype);
        row["user"] = json!(42);
        row["bot_id"] = json!("B_SYN");
        held(row, HoldReason::MissingIdentifier);
        let mut row = broadcast(subtype);
        row.as_object_mut().unwrap().remove("user");
        row["bot_id"] = json!("B_SYN");
        assert!(parse(&[row]).report.coverage.complete);
    }
    let mut row = message("file_share");
    row.as_object_mut().unwrap().remove("files");
    row["file"] = json!({"name":"safe.txt"});
    held(row, HoldReason::MissingIdentifier);
}

fn parse_with_revision(revision: &str, rows: &[Value]) -> archive_sources::ImportBatch {
    ImportParser::new(revision)
        .unwrap()
        .parse(
            &serde_json::to_vec(rows).unwrap(),
            &mapping(),
            SourceKind::History,
            ImportProvenance::new("synthetic", "2026-10-22", SourceKind::History).unwrap(),
        )
        .unwrap()
}

#[test]
fn public_collector_revision_stores_off_allowlist_subtype_as_message() {
    let row = json!({"type":"message","subtype":"future_subtype","user":"U_SYN",
        "text":"SYNTHETIC_PRIVATE_TEXT","ts":"1700000000.000001","files":[file()]});
    let batch = parse_with_revision(PUBLIC_COLLECTOR_PARSER_REVISION, std::slice::from_ref(&row));
    assert!(batch.held.is_empty());
    assert_eq!(batch.events.len(), 1);
    assert_eq!(batch.report.coverage.records_held, 0);
    match &batch.events[0].change {
        Change::Upsert {
            text,
            author_id,
            subtype,
            files,
            ..
        } => {
            assert_eq!(subtype.as_deref(), Some("future_subtype"));
            assert_eq!(text, "SYNTHETIC_PRIVATE_TEXT");
            assert_eq!(author_id, "U_SYN");
            assert_eq!(files.len(), 1);
        }
        other => panic!("expected an upsert, got {other:?}"),
    }
    batch.metadata(&mapping()).unwrap();

    // The older revisions keep the held behavior, so offline replays are unchanged.
    let default_batch = parse(std::slice::from_ref(&row));
    assert!(default_batch.events.is_empty());
    assert_eq!(default_batch.held[0].reason, HoldReason::UnknownSubtype);
}

#[test]
fn public_collector_revision_keeps_unsafe_unknown_subtypes_held() {
    let base = |subtype: &str| {
        json!({"type":"message","subtype":subtype,"user":"U_SYN",
            "text":"SYNTHETIC_PRIVATE_TEXT","ts":"1700000000.000001"})
    };
    // Whitespace or control characters cannot pass the event identifier check.
    for subtype in ["bad subtype", " padded", "tab\tname"] {
        let batch = parse_with_revision(PUBLIC_COLLECTOR_PARSER_REVISION, &[base(subtype)]);
        assert!(batch.events.is_empty(), "{subtype:?}");
        assert_eq!(
            batch.held[0].reason,
            HoldReason::UnknownSubtype,
            "{subtype:?}"
        );
    }
    let mut hidden = base("future_subtype");
    hidden["hidden"] = json!(true);
    let batch = parse_with_revision(PUBLIC_COLLECTOR_PARSER_REVISION, &[hidden]);
    assert!(batch.events.is_empty());
    assert_eq!(batch.held[0].reason, HoldReason::UnsupportedShape);
    let mut not_message = base("future_subtype");
    not_message["type"] = json!("event");
    let batch = parse_with_revision(PUBLIC_COLLECTOR_PARSER_REVISION, &[not_message]);
    assert!(batch.events.is_empty());
    assert_eq!(batch.held[0].reason, HoldReason::UnsupportedShape);
    let batch = parse_with_revision(
        PUBLIC_COLLECTOR_PARSER_REVISION,
        &[json!({"subtype":["x"]})],
    );
    assert!(batch.events.is_empty());
    assert_eq!(batch.held[0].reason, HoldReason::UnknownSubtype);
}

/// Slack's placeholder for a deleted thread parent that still has replies.
fn deleted_parent(ts: &str) -> Value {
    json!({"type":"message","subtype":"tombstone","hidden":true,"user":"USLACKBOT",
        "text":"This message was deleted.","ts":ts,"thread_ts":ts,"reply_count":2})
}

#[test]
fn public_collector_v7_stores_the_deleted_thread_parent_placeholder_as_a_root() {
    let row = deleted_parent("1700000000.000001");
    let batch = parse_with_revision(PUBLIC_COLLECTOR_PARSER_REVISION, std::slice::from_ref(&row));
    assert!(batch.held.is_empty());
    assert!(batch.report.held_shapes.is_empty());
    assert_eq!(batch.events.len(), 1);
    let Change::Upsert {
        subtype,
        thread_ts,
        author_id,
        ..
    } = &batch.events[0].change
    else {
        panic!("expected an upsert");
    };
    assert_eq!(subtype.as_deref(), Some(DELETED_PARENT_SUBTYPE));
    // `thread_ts == ts` is the canonical root form, so the thread's replies
    // are selected for collection.
    assert!(thread_ts.is_none());
    assert_eq!(author_id, "USLACKBOT");
    batch.metadata(&mapping()).unwrap();

    // v6 (production 10-22 to 11-09) holds the same record; the held-record
    // log carries only its value-free shape.
    let v6 = parse_with_revision(
        PUBLIC_COLLECTOR_PARSER_REVISION_V6,
        std::slice::from_ref(&row),
    );
    assert!(v6.events.is_empty());
    assert_eq!(v6.held[0].reason, HoldReason::UnsupportedShape);
    assert_eq!(
        v6.report.held_shapes,
        vec![
            "index=0 reason=unsupported_shape subtype=tombstone type=message hidden=true \
             thread=self root=false files=false \
             keys=hidden,reply_count,subtype,text,thread_ts,ts,type,user"
                .to_owned()
        ]
    );
    // Every older revision keeps holding it.
    assert!(parse(std::slice::from_ref(&row)).events.is_empty());
}

#[test]
fn public_collector_v7_keeps_other_hidden_records_and_misplaced_placeholders_held() {
    let mut other_hidden = deleted_parent("1700000000.000001");
    other_hidden["subtype"] = json!("future_subtype");
    let mut without_thread = deleted_parent("1700000000.000001");
    without_thread.as_object_mut().unwrap().remove("thread_ts");
    let mut in_another_thread = deleted_parent("1700000000.000002");
    in_another_thread["thread_ts"] = json!("1700000000.000001");
    let mut hidden_not_true = deleted_parent("1700000000.000001");
    hidden_not_true["hidden"] = json!("yes");
    for row in [
        other_hidden,
        without_thread,
        in_another_thread,
        hidden_not_true,
    ] {
        let batch =
            parse_with_revision(PUBLIC_COLLECTOR_PARSER_REVISION, std::slice::from_ref(&row));
        assert!(batch.events.is_empty(), "{row}");
        assert_eq!(batch.held[0].reason, HoldReason::UnsupportedShape, "{row}");
        assert_eq!(batch.report.held_shapes.len(), 1, "{row}");
    }
}

#[test]
fn public_collector_v7_stores_a_broadcast_whose_root_is_the_deleted_parent() {
    let mut row = broadcast("thread_broadcast");
    let mut root = deleted_parent("1700000000.000001");
    root["team"] = json!("T_SYN");
    row["root"] = root;
    let batch = parse_with_revision(PUBLIC_COLLECTOR_PARSER_REVISION, std::slice::from_ref(&row));
    assert!(batch.held.is_empty());
    let Change::Upsert {
        text, thread_ts, ..
    } = &batch.events[0].change
    else {
        panic!("expected an upsert");
    };
    // The reply keeps its own snapshot; the placeholder root only confirms
    // the thread.
    assert_eq!(text, "SYNTHETIC_PRIVATE_TEXT");
    assert_eq!(thread_ts.as_ref().unwrap().as_str(), "1700000000.000001");
    let v6 = parse_with_revision(PUBLIC_COLLECTOR_PARSER_REVISION_V6, &[row]);
    assert_eq!(v6.held[0].reason, HoldReason::UnsupportedShape);
}

#[test]
fn held_record_shapes_never_carry_values_and_are_never_serialized() {
    let row = json!({"type":"message","subtype":"Bad Subtype","hidden":"yes",
        "user":"U_SECRET_ID","text":"SYNTHETIC_PRIVATE_TEXT","ts":"1700000000.000001",
        "thread_ts":"1700000000.000000","Weird Key":"x","channel":"C_SYN"});
    let batch = parse_with_revision(PUBLIC_COLLECTOR_PARSER_REVISION, &[row]);
    assert_eq!(batch.report.held_shapes.len(), 1);
    let shape = &batch.report.held_shapes[0];
    for value in [
        "SYNTHETIC_PRIVATE_TEXT",
        "U_SECRET_ID",
        "1700000000",
        "Bad",
        "Weird",
        "C_SYN",
        "yes",
    ] {
        assert!(!shape.contains(value), "{shape}");
    }
    assert!(
        shape.contains("subtype=other type=message hidden=other thread=other"),
        "{shape}"
    );
    let serialized = serde_json::to_string(&batch.report).unwrap();
    assert!(!serialized.contains("held_shapes"));

    let rows = (0..25).map(|_| json!({"type":"event"})).collect::<Vec<_>>();
    let many = parse_with_revision(PUBLIC_COLLECTOR_PARSER_REVISION, &rows);
    assert_eq!(many.held.len(), 25);
    assert_eq!(many.report.held_shapes.len(), 20);
}

/// What Slack returned on 2026-11-14 and 11-25 for a file that no longer
/// exists: a stub without a name (later `mode: tombstone`).
fn file_not_found_stub() -> Value {
    json!({"id":"F_GONE","created":1700000000,"timestamp":1700000000,
        "user":"U_SYN","filetype":"","file_access":"file_not_found"})
}

fn message_with_files(files: Vec<Value>) -> Value {
    json!({"type":"message","user":"U_SYN","text":"SYNTHETIC_PRIVATE_TEXT",
        "ts":"1700000000.000001","files":files})
}

fn unresolved_reasons(
    revision: &str,
    files: Vec<Value>,
) -> (
    Vec<UnresolvedFileReason>,
    usize,
    archive_sources::ImportBatch,
) {
    let batch = parse_with_revision(revision, &[message_with_files(files)]);
    assert!(batch.held.is_empty());
    let Change::Upsert {
        files,
        unresolved_files,
        ..
    } = &batch.events[0].change
    else {
        panic!("expected an upsert");
    };
    let reasons = unresolved_files.iter().map(|file| file.reason).collect();
    let resolved = files.len();
    (reasons, resolved, batch)
}

#[test]
fn public_collector_revisions_are_distinct_and_ordered() {
    assert_eq!(
        PUBLIC_COLLECTOR_PARSER_REVISION_V6,
        "slack-standard-offline-v6"
    );
    assert_eq!(
        PUBLIC_COLLECTOR_PARSER_REVISION_V7,
        "slack-standard-offline-v7"
    );
    assert_eq!(
        PUBLIC_COLLECTOR_PARSER_REVISION_V8,
        "slack-standard-offline-v8"
    );
    assert_eq!(
        PUBLIC_COLLECTOR_PARSER_REVISION,
        "slack-standard-offline-v9"
    );
}

#[test]
fn public_collector_v8_and_later_read_a_file_not_found_stub_as_a_deleted_file() {
    for revision in [
        PUBLIC_COLLECTOR_PARSER_REVISION_V8,
        PUBLIC_COLLECTOR_PARSER_REVISION,
    ] {
        assert_stub_is_a_deleted_file(revision);
    }
}

fn assert_stub_is_a_deleted_file(revision: &str) {
    let (reasons, resolved, batch) =
        unresolved_reasons(revision, vec![file(), file_not_found_stub()]);
    assert_eq!(reasons, [UnresolvedFileReason::Deleted]);
    assert_eq!(resolved, 1);
    // The stub is still an unresolved attachment, so the page stays partial
    // until the store's deleted-files rule accepts it; the audit keeps the
    // original position and the exact reason.
    assert!(!batch.report.coverage.complete);
    assert_eq!(batch.report.coverage.records_with_unresolved_attachments, 1);
    let metadata = batch.metadata(&mapping()).unwrap();
    assert_eq!(metadata.attachments_unresolved, 1);
    assert_eq!(metadata.unresolved_attachments[0].attachment_index, 1);
    assert_eq!(
        metadata.unresolved_attachments[0].reason,
        UnresolvedFileReason::Deleted
    );
    let Change::Upsert {
        unresolved_files, ..
    } = &batch.events[0].change
    else {
        panic!("expected an upsert");
    };
    assert_eq!(unresolved_files[0].name, None);
    assert_eq!(unresolved_files[0].lineage.parser_revision, revision);
}

#[test]
fn older_revisions_keep_a_file_not_found_stub_as_metadata_missing() {
    for revision in [
        PUBLIC_COLLECTOR_PARSER_REVISION_V7,
        PUBLIC_COLLECTOR_PARSER_REVISION_V6,
        DEFAULT_PARSER_REVISION,
    ] {
        let (reasons, resolved, _) = unresolved_reasons(revision, vec![file_not_found_stub()]);
        assert_eq!(
            reasons,
            [UnresolvedFileReason::MetadataMissing],
            "{revision}"
        );
        assert_eq!(resolved, 0);
    }
}

#[test]
fn public_collector_reads_only_the_file_not_found_stub_as_deleted() {
    // The same element after Slack tombstoned it: the existing reason.
    let mut tombstone = file_not_found_stub();
    tombstone["mode"] = json!("tombstone");
    tombstone.as_object_mut().unwrap().remove("file_access");
    let (reasons, _, _) = unresolved_reasons(PUBLIC_COLLECTOR_PARSER_REVISION, vec![tombstone]);
    assert_eq!(reasons, [UnresolvedFileReason::Tombstoned]);

    // A tombstone that still carries file_not_found keeps the stronger reason.
    let mut both = file_not_found_stub();
    both["mode"] = json!("tombstone");
    let (reasons, _, _) = unresolved_reasons(PUBLIC_COLLECTOR_PARSER_REVISION, vec![both]);
    assert_eq!(reasons, [UnresolvedFileReason::Tombstoned]);

    // Other nameless elements are not guessed at.
    let mut other_access = file_not_found_stub();
    other_access["file_access"] = json!("future_value");
    let mut no_access = file_not_found_stub();
    no_access.as_object_mut().unwrap().remove("file_access");
    let mut null_name = file_not_found_stub();
    null_name["name"] = Value::Null;
    null_name["file_access"] = json!("other");
    for stub in [other_access, no_access, null_name] {
        let (reasons, _, _) = unresolved_reasons(PUBLIC_COLLECTOR_PARSER_REVISION, vec![stub]);
        assert_eq!(reasons, [UnresolvedFileReason::MetadataMissing]);
    }

    // Access-limited and deleted flags keep their own reasons.
    let mut limited = file_not_found_stub();
    limited["file_access"] = json!("check_file_info");
    let mut flagged = file_not_found_stub();
    flagged["is_deleted"] = json!(true);
    let (reasons, _, _) = unresolved_reasons(
        PUBLIC_COLLECTOR_PARSER_REVISION,
        vec![limited, {
            let mut second = flagged;
            second["id"] = json!("F_FLAGGED");
            second
        }],
    );
    assert_eq!(
        reasons,
        [
            UnresolvedFileReason::AccessLimited,
            UnresolvedFileReason::Deleted
        ]
    );

    // An element that names a file is an ordinary attachment, whatever its
    // file_access says.
    let mut named = file_not_found_stub();
    named["name"] = json!("safe.txt");
    let (reasons, resolved, batch) =
        unresolved_reasons(PUBLIC_COLLECTOR_PARSER_REVISION, vec![named]);
    assert!(reasons.is_empty());
    assert_eq!(resolved, 1);
    assert!(batch.report.coverage.complete);
}

#[test]
fn public_collector_v7_still_stores_what_it_stored() {
    let row = json!({"type":"message","subtype":"future_subtype","user":"U_SYN",
        "text":"SYNTHETIC_PRIVATE_TEXT","ts":"1700000000.000001"});
    let batch = parse_with_revision(PUBLIC_COLLECTOR_PARSER_REVISION_V7, &[row]);
    assert!(batch.held.is_empty());
    assert_eq!(batch.events.len(), 1);
    let placeholder = deleted_parent("1700000000.000002");
    let batch = parse_with_revision(PUBLIC_COLLECTOR_PARSER_REVISION_V7, &[placeholder]);
    assert!(batch.held.is_empty());
    assert_eq!(batch.events.len(), 1);
}

#[test]
fn public_collector_v9_event_ids_carry_the_revision_and_older_revisions_keep_theirs() {
    let rows = [
        message_with_files(vec![file_not_found_stub()]),
        json!({"subtype":"message_deleted","deleted_ts":"1700000000.000009"}),
    ];
    let bytes = serde_json::to_vec(&rows).unwrap();
    let sha = format!("{:x}", Sha256::digest(&bytes));
    assert!(PUBLIC_COLLECTOR_PARSER_REVISION.ends_with("-v9"));
    for (index, event) in parse_with_revision(PUBLIC_COLLECTOR_PARSER_REVISION, &rows)
        .events
        .iter()
        .enumerate()
    {
        assert_eq!(event.event_id, format!("offline:v9:{sha}:{index:08}"));
    }
    // Every earlier revision keeps `offline:<sha>:<index>`, so ids already in
    // the inbox and the offline replays do not change.
    for revision in [
        PUBLIC_COLLECTOR_PARSER_REVISION_V8,
        PUBLIC_COLLECTOR_PARSER_REVISION_V7,
        PUBLIC_COLLECTOR_PARSER_REVISION_V6,
        DEFAULT_PARSER_REVISION,
    ] {
        let batch = parse_with_revision(revision, &rows);
        assert_eq!(batch.events.len(), 2, "{revision}");
        for (index, event) in batch.events.iter().enumerate() {
            assert_eq!(
                event.event_id,
                format!("offline:{sha}:{index:08}"),
                "{revision}"
            );
        }
    }
    // The same bytes under v8 and v9 are different events: the inbox keeps the
    // first payload of an id, and the two revisions' payloads differ.
    let v8 = parse_with_revision(PUBLIC_COLLECTOR_PARSER_REVISION_V8, &rows);
    let v9 = parse_with_revision(PUBLIC_COLLECTOR_PARSER_REVISION, &rows);
    assert_ne!(v8.events[0].event_id, v9.events[0].event_id);
    assert_eq!(v9.report.event_ids[0], v9.events[0].event_id);
    v9.metadata(&mapping()).unwrap();
}

#[test]
fn public_collector_v9_reads_pages_as_v8_does_apart_from_ids_and_revision() {
    let mut tombstoned = file_not_found_stub();
    tombstoned["mode"] = json!("tombstone");
    let rows = [
        message_with_files(vec![file(), file_not_found_stub()]),
        message_with_files(vec![tombstoned]),
        json!({"type":"message","subtype":"future_subtype","user":"U_SYN",
            "text":"SYNTHETIC_PRIVATE_TEXT","ts":"1700000000.000002"}),
        deleted_parent("1700000000.000003"),
        json!({"type":"message","hidden":true,"user":"U_SYN",
            "text":"SYNTHETIC_PRIVATE_TEXT","ts":"1700000000.000004"}),
        json!({"subtype":"message_deleted","deleted_ts":"1700000000.000005"}),
    ];
    let v8 = parse_with_revision(PUBLIC_COLLECTOR_PARSER_REVISION_V8, &rows);
    let v9 = parse_with_revision(PUBLIC_COLLECTOR_PARSER_REVISION, &rows);
    assert!(!v8.events.is_empty() && !v8.held.is_empty());
    let as_v8 = |value: Value| -> Value {
        serde_json::from_str(
            &value
                .to_string()
                .replace("offline:v9:", "offline:")
                .replace(
                    PUBLIC_COLLECTOR_PARSER_REVISION,
                    PUBLIC_COLLECTOR_PARSER_REVISION_V8,
                ),
        )
        .unwrap()
    };
    assert_eq!(
        as_v8(serde_json::to_value(&v9.events).unwrap()),
        serde_json::to_value(&v8.events).unwrap()
    );
    assert_eq!(
        as_v8(serde_json::to_value(v9.metadata(&mapping()).unwrap()).unwrap()),
        serde_json::to_value(v8.metadata(&mapping()).unwrap()).unwrap()
    );
}
