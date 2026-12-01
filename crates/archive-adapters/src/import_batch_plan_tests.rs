use super::*;

pub(super) fn collection_fixture() -> (Vec<u8>, PinnedPublicCollectionPlan) {
    let workspace_id = Uuid::from_u128(2);
    let database_identity = Uuid::from_u128(7);
    let plan = PublicCollectionPlan {
        version: 1,
        database_identity,
        workspace_id,
        slack_team_id: "T00000001".into(),
        db_logical_hash: digest(&("slacklogger.ledger.database.v1", database_identity)).unwrap(),
        targets: (0..2)
            .map(|index| PublicTargetBinding {
                workspace_id,
                channel_id: Uuid::from_u128(3 + index),
                slack_team_id: "T00000001".into(),
                slack_channel_id: format!("C0000000{}", index + 1),
                mapping_evidence_hash: format!("{}", index + 1).repeat(64),
                channel_kind: archive_core::public_collection::PublicChannelKind::Public,
            })
            .collect(),
    };
    let bytes = serde_json::to_vec(&plan).unwrap();
    let hash: String = Sha256::digest(&bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let admitted = PinnedPublicCollectionPlan::parse_pinned(&bytes, &hash).unwrap();
    (bytes, admitted)
}

#[test]
fn collection_pin_binds_exact_external_id_evidence_and_database_identity() {
    let (bytes, admitted) = collection_fixture();
    assert!(PinnedPublicCollectionPlan::parse_pinned(&bytes, &"0".repeat(64)).is_err());
    let mut bad = admitted.plan().targets[0].clone();
    bad.slack_team_id = "T00000009".into();
    assert!(admitted.admits(&bad).is_err());
    bad = admitted.plan().targets[0].clone();
    bad.slack_channel_id = admitted.plan().targets[1].slack_channel_id.clone();
    assert!(admitted.admits(&bad).is_err());
    bad = admitted.plan().targets[0].clone();
    bad.mapping_evidence_hash = "f".repeat(64);
    assert!(admitted.admits(&bad).is_err());
    let mut value = serde_json::to_value(admitted.plan()).unwrap();
    value["database_identity"] = serde_json::json!(Uuid::from_u128(99));
    let bytes = serde_json::to_vec(&value).unwrap();
    let hash: String = Sha256::digest(&bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert!(PinnedPublicCollectionPlan::parse_pinned(&bytes, &hash).is_err());
}

#[test]
fn bounded_two_channel_wave_is_metadata_only_and_not_self_admitting() {
    let (_, collection) = collection_fixture();
    let mut plan = PublicImportBatchPlan {
        revision: "public-native-import-wave-v1".into(),
        wave_id: Uuid::from_u128(10),
        collection_plan_sha256: collection.sha256().into(),
        admitted_sha256: String::new(),
        batches: collection
            .plan()
            .targets
            .iter()
            .enumerate()
            .map(|(index, target)| PublicImportBatchRef {
                reference_index: index as u32 + 1,
                batch_id: Uuid::from_u128(index as u128 + 20),
                target: target.clone(),
                manifest_sha256: format!("{}", index + 3).repeat(64),
                pin_sha256: "5".repeat(64),
                locators_sha256: "6".repeat(64),
                unit_count: 1,
                observation_count: 1,
            })
            .collect(),
    };
    assert!(plan.validate(&collection).is_err());
    let bytes = serde_json::to_vec(&plan).unwrap();
    let hash: String = Sha256::digest(&bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let parsed = PublicImportBatchPlan::parse_pinned(&bytes, &hash, &collection).unwrap();
    assert_eq!(parsed.batches().len(), 2);
    let reference = parsed.reference(1).unwrap();
    assert!(
        parsed
            .validate_input_pins(
                1,
                &reference.manifest_sha256,
                &reference.pin_sha256,
                &reference.locators_sha256
            )
            .is_ok()
    );
    assert!(
        parsed
            .validate_input_pins(
                1,
                &reference.manifest_sha256,
                &"f".repeat(64),
                &reference.locators_sha256
            )
            .is_err()
    );
    let summary = parsed.summarize(&collection, &[]).unwrap();
    assert_eq!(summary.missing_batches, 2);
    assert_eq!(summary.unregistered_observations, 2);
    assert!(!summary.complete_for_wave);
    plan.admitted_sha256 = hash;
    plan.batches[1].batch_id = plan.batches[0].batch_id;
    assert!(plan.validate(&collection).is_err());
    plan.batches = vec![plan.batches[0].clone(); MAX_PUBLIC_IMPORT_BATCH_REFS + 1];
    assert!(plan.validate(&collection).is_err());
    assert!(
        verify_public_metadata(
            &vec![b' '; MAX_PUBLIC_IMPORT_METADATA_BYTES + 1],
            &"a".repeat(64)
        )
        .is_err()
    );
}
