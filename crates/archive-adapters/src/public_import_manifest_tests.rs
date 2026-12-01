use super::*;
use archive_core::public_collection::{PublicCollectionPlan, PublicTargetBinding};

fn fixture(channel: u128) -> (Vec<u8>, PublicLedgerManifestPin, PinnedPublicCollectionPlan) {
    let target = PublicTargetBinding {
        workspace_id: Uuid::from_u128(2),
        channel_id: Uuid::from_u128(channel),
        slack_team_id: "T00000001".into(),
        slack_channel_id: format!("C0000000{}", channel - 2),
        mapping_evidence_hash: "c".repeat(64),
        channel_kind: archive_core::public_collection::PublicChannelKind::Public,
    };
    let database_identity = Uuid::from_u128(7);
    let plan = PublicCollectionPlan {
        version: 1,
        database_identity,
        db_logical_hash: digest(&("slacklogger.ledger.database.v1", database_identity)).unwrap(),
        workspace_id: target.workspace_id,
        slack_team_id: target.slack_team_id.clone(),
        targets: vec![target.clone()],
    };
    let plan_bytes = serde_json::to_vec(&plan).unwrap();
    let collection =
        PinnedPublicCollectionPlan::parse_pinned(&plan_bytes, &hex(&plan_bytes)).unwrap();
    let source = "a".repeat(64);
    let coordinate = serde_json::json!({"source_sha256":source,"direct_index_0based":0});
    let unit = LedgerUnit {
        unit_id: Uuid::from_u128(9),
        unit_index: 1,
        original_source_sha256: source.clone(),
        observations: vec![LedgerObservation {
            observation_id: digest(
                &serde_json::json!({"source_kind":"daily","source_coordinate":coordinate}),
            )
            .unwrap(),
            coordinate_sha256: digest(&coordinate).unwrap(),
            original_ordinal: 0,
            record_index: 0,
        }],
    };
    let manifest = PublicLedgerImportManifest {
        revision: "ledger-public-native-manifest-v1".into(),
        collection_plan_sha256: collection.sha256().into(),
        target: target.clone(),
        batch: LedgerBatch {
            batch_id: Uuid::from_u128(10),
            manifest_sha256: "b".repeat(64),
            manifest_batch_id: "synthetic-public-original".into(),
            database_target_sha256: plan.db_logical_hash,
            workspace_id: target.workspace_id,
            channel_id: target.channel_id,
            parser_revision: archive_sources::PUBLIC_IMPORT_PARSER_REVISION.into(),
            converter_revision: None,
            mapping_revision: "synthetic-public-v1".into(),
            mapping_evidence_sha256: target.mapping_evidence_hash.clone(),
            unit_count: 1,
            observation_count: 1,
        },
        units: vec![unit],
        admitted_manifest_sha256: String::new(),
    };
    let bytes = serde_json::to_vec(&manifest).unwrap();
    let pin = PublicLedgerManifestPin {
        manifest_file_sha256: hex(&bytes),
        source_manifest_sha256: manifest.batch.manifest_sha256,
        collection_plan_sha256: collection.sha256().into(),
        target,
        mapping_revision: manifest.batch.mapping_revision,
        approved_source_sha256: BTreeSet::from([source]),
    };
    (bytes, pin, collection)
}

fn hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[test]
fn separate_public_manifest_admits_two_channels_without_changing_fixed_v1() {
    for channel in [3, 4] {
        let (bytes, pin, plan) = fixture(channel);
        let parsed = PublicLedgerImportManifest::parse_pinned(&bytes, &pin, &plan).unwrap();
        assert_eq!(parsed.target().channel_id, Uuid::from_u128(channel));
        assert_eq!(parsed.units()[0].observations[0].original_ordinal, 0);
        assert!(parsed.validate_pin(&pin, &plan).is_ok());
        let direct: PublicLedgerImportManifest = serde_json::from_slice(&bytes).unwrap();
        assert!(direct.validate_pin(&pin, &plan).is_err());
    }
}

#[test]
fn public_manifest_rejects_rehashed_scope_converter_id_and_ordinal_tampering() {
    for field in [
        "team",
        "channel",
        "internal",
        "mapping",
        "converter",
        "parser",
        "ordinal",
        "coordinate",
        "observation",
        "unknown",
    ] {
        let (bytes, mut pin, plan) = fixture(3);
        let mut v: Value = serde_json::from_slice(&bytes).unwrap();
        match field {
            "team" => v["target"]["slack_team_id"] = "T00000009".into(),
            "channel" => v["target"]["slack_channel_id"] = "C00000009".into(),
            "internal" => v["batch"]["channel_id"] = serde_json::json!(Uuid::from_u128(99)),
            "mapping" => v["batch"]["mapping_evidence_sha256"] = "f".repeat(64).into(),
            "converter" => v["batch"]["converter_revision"] = "legacy-decoded-table-v2".into(),
            "parser" => v["batch"]["parser_revision"] = "slack-standard-offline-v4".into(),
            "ordinal" => v["units"][0]["observations"][0]["original_ordinal"] = 12.into(),
            "coordinate" => {
                v["units"][0]["observations"][0]["coordinate_sha256"] = "f".repeat(64).into()
            }
            "observation" => {
                v["units"][0]["observations"][0]["observation_id"] = "f".repeat(64).into()
            }
            _ => v["body"] = "not allowed".into(),
        }
        let changed = serde_json::to_vec(&v).unwrap();
        pin.manifest_file_sha256 = hex(&changed);
        assert!(
            PublicLedgerImportManifest::parse_pinned(&changed, &pin, &plan).is_err(),
            "{field}"
        );
    }
}

#[test]
fn public_manifest_rejects_external_pin_target_swap_and_extra_source() {
    let (bytes, mut pin, plan) = fixture(3);
    pin.target.slack_channel_id = "C00000009".into();
    assert!(PublicLedgerImportManifest::parse_pinned(&bytes, &pin, &plan).is_err());
    let (bytes, mut pin, plan) = fixture(3);
    pin.approved_source_sha256.insert("f".repeat(64));
    assert!(PublicLedgerImportManifest::parse_pinned(&bytes, &pin, &plan).is_err());
}
