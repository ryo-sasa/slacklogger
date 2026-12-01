//! Offline synthetic source tests; DB/CLI execution is the sole operator's job.
use super::*;
use archive_core::public_collection::{PublicCollectionPlan, PublicTargetBinding};
use serde_json::json;

fn file(root: &Path, name: &str, value: serde_json::Value) -> (PathBuf, String) {
    let path = root.join(name);
    let bytes = serde_json::to_vec(&value).unwrap();
    fs::write(&path, &bytes).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    (path, hash(&bytes))
}
fn fixture() -> ContextArgs {
    let root = env::var_os("SLACKLOGGER_PUBLIC_NATIVE_TEST_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(env::temp_dir)
        .join(format!(
            "slacklogger-public-import-synthetic-{}",
            Uuid::new_v4()
        ));
    fs::create_dir(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    let root = root.canonicalize().unwrap();
    let identity = Uuid::from_u128(7);
    let workspace_id = Uuid::from_u128(2);
    let plan = PublicCollectionPlan {
        version: 1,
        database_identity: identity,
        db_logical_hash: hash(
            &serde_json::to_vec(&("slacklogger.ledger.database.v1", identity)).unwrap(),
        ),
        workspace_id,
        slack_team_id: slacklogger::production_admission::TEAM.into(),
        targets: (0..140)
            .map(|i| PublicTargetBinding {
                workspace_id,
                channel_id: Uuid::from_u128(1000 + i),
                slack_team_id: slacklogger::production_admission::TEAM.into(),
                slack_channel_id: format!("C{i:08}"),
                mapping_evidence_hash: "a".repeat(64),
                channel_kind: archive_core::public_collection::PublicChannelKind::Public,
            })
            .collect(),
    };
    let (plan_path, plan_sha) = file(&root, "plan.json", serde_json::to_value(&plan).unwrap());
    let (original, source_sha) = file(
        &root,
        "synthetic-original.json",
        json!([
        {"type":"message","ts":"1900000000.000001","user":"U00000001","text":"SYNTHETIC ONLY"}]),
    );
    let coordinate = json!({"source_sha256":source_sha,"direct_index_0based":0});
    let batch_id = Uuid::from_u128(9);
    let manifest = json!({"revision":"ledger-public-native-manifest-v1", "collection_plan_sha256":plan_sha,
        "target":plan.targets[0], "batch":{"batch_id":batch_id,"manifest_sha256":"b".repeat(64),
        "manifest_batch_id":"synthetic-public", "database_target_sha256":plan.db_logical_hash,
        "workspace_id":workspace_id,"channel_id":plan.targets[0].channel_id,
        "parser_revision":PUBLIC_IMPORT_PARSER_REVISION,"converter_revision":null,
        "mapping_revision":"synthetic-public-v1","mapping_evidence_sha256":"a".repeat(64),
        "unit_count":1,"observation_count":1}, "units":[{"unit_id":Uuid::from_u128(10),"unit_index":1,
        "original_source_sha256":source_sha,"observations":[{"original_ordinal":0,"record_index":0,
        "coordinate_sha256":hash(&serde_json::to_vec(&coordinate).unwrap()),
        "observation_id":hash(&serde_json::to_vec(&json!({"source_kind":"daily","source_coordinate":coordinate})).unwrap())}]}]});
    let (manifest_path, manifest_sha) = file(&root, "manifest.json", manifest);
    let (pin_path, pin_sha) = file(
        &root,
        "pin.json",
        json!({"manifest_file_sha256":manifest_sha,
        "source_manifest_sha256":"b".repeat(64),"collection_plan_sha256":plan_sha,"target":plan.targets[0],
        "mapping_revision":"synthetic-public-v1","approved_source_sha256":[source_sha]}),
    );
    let (locators, locators_sha) = file(
        &root,
        "locators.json",
        json!({"revision":"ledger-native-locators-v1",
        "entries":[{"unit_index":1,"source_sha256":source_sha,"path":original}]}),
    );
    let (roots, roots_sha) = file(
        &root,
        "roots.json",
        json!({"revision":"public-native-original-roots-v1","roots":[root]}),
    );
    let (wave, wave_sha) = file(
        &root,
        "wave.json",
        json!({"revision":"public-native-import-wave-v1",
        "wave_id":Uuid::from_u128(11),"collection_plan_sha256":plan_sha,"batches":[{
        "reference_index":1,"batch_id":batch_id,"target":plan.targets[0],"manifest_sha256":manifest_sha,
        "pin_sha256":pin_sha,"locators_sha256":locators_sha,"unit_count":1,"observation_count":1}]}),
    );
    ContextArgs {
        plan: plan_path,
        plan_sha256: plan_sha,
        wave,
        wave_sha256: wave_sha,
        reference_index: 1,
        manifest: manifest_path,
        manifest_sha256: manifest_sha,
        pin: pin_path,
        pin_sha256: pin_sha,
        locators,
        locators_sha256: locators_sha,
        roots,
        roots_sha256: roots_sha,
    }
    // All artifacts retained; no fixture cleanup or raw printing.
}

#[test]
fn context_metadata_only_exact_frozen_scope_wave_and_parser_binding() {
    let args = fixture();
    let context = load_context_for_mode(&args, Some(MODE)).unwrap();
    assert_eq!(context.collection.plan().targets.len(), 140);
    assert_eq!(
        context.manifest.batch().parser_revision,
        PUBLIC_IMPORT_PARSER_REVISION
    );
    fs::remove_file(&context.locators.entries[0].path).unwrap(); // This owned SYNTHETIC fixture only.
    assert!(
        load_context_for_mode(&args, Some(MODE)).is_ok(),
        "status must not open original bodies"
    );
    assert!(load_context_for_mode(&args, Some("production-k22")).is_err());
    let mut wrong = args;
    wrong.reference_index = 2;
    assert!(load_context_for_mode(&wrong, Some(MODE)).is_err());
    wrong.reference_index = 1;
    wrong.wave_sha256 = "f".repeat(64);
    assert!(load_context_for_mode(&wrong, Some(MODE)).is_err());
}

#[test]
fn metadata_symlink_hardlink_permission_and_bound_fail_closed() {
    let args = fixture();
    let parent = args.plan.parent().unwrap();
    let link = parent.join("metadata-symlink");
    std::os::unix::fs::symlink(&args.plan, &link).unwrap();
    assert!(read_pinned(&link, &args.plan_sha256).is_err());
    fs::hard_link(&args.plan, parent.join("metadata-hardlink")).unwrap();
    assert!(read_pinned(&args.plan, &args.plan_sha256).is_err());
    fs::set_permissions(&args.pin, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(read_pinned(&args.pin, &args.pin_sha256).is_err());
    assert!(read_file(&args.manifest, 1, true).is_err());
}

#[test]
fn endpoint_and_role_not_selected_by_a_pinned_document() {
    let base = "postgres://slacklogger_app@127.0.0.1:55434/slacklogger_k22";
    assert!(validate_database_options(&PgConnectOptions::from_str(base).unwrap()).is_ok());
    for invalid in [
        base.replace("55434", "55435"),
        base.replace("slacklogger_app", "slacklogger_owner"),
        base.replace("127.0.0.1", "localhost"),
        base.replace("slacklogger_k22", "slacklogger_tde_test"),
    ] {
        assert!(validate_database_options(&PgConnectOptions::from_str(&invalid).unwrap()).is_err());
    }
}

#[test]
fn explicit_modes_do_not_relax_legacy_single_principal_gate() {
    let args = fixture();
    let status = Command::LedgerStatusPublic { context: args };
    assert!(crate::validate_command_mode(Some(MODE), &status).is_ok());
    for mode in [
        None,
        Some("d0"),
        Some("production-k22"),
        Some("production-public-collector"),
    ] {
        assert!(crate::validate_command_mode(mode, &status).is_err());
    }
    for command in [
        Command::Migrate,
        Command::LedgerStatus {
            batch_id: Uuid::from_u128(9),
            initial_k22: false,
        },
    ] {
        assert!(crate::validate_command_mode(Some(MODE), &command).is_err());
    }
}

#[test]
fn roots_are_explicit_nonoverlapping_and_locator_escape_is_rejected() {
    let args = fixture();
    let context = load_context_for_mode(&args, Some(MODE)).unwrap();
    let root = args.plan.parent().unwrap().to_path_buf();
    let roots = Roots {
        revision: "public-native-original-roots-v1".into(),
        roots: vec![root.clone()],
    };
    assert!(validate_locators(&context.locators, &roots, &context.manifest).is_ok());
    for invalid in [
        vec![PathBuf::from("/")],
        vec![root.clone(), root.join("child")],
        vec![PathBuf::from("relative")],
    ] {
        assert!(
            validate_roots(&Roots {
                revision: roots.revision.clone(),
                roots: invalid
            })
            .is_err()
        );
    }
    let mut locators = context.locators;
    locators.entries[0].path = root.join("../outside.json");
    assert!(validate_locators(&locators, &roots, &context.manifest).is_err());
}

#[test]
fn production_scope_cannot_be_trimmed_to_a_stage_or_autoexpanded() {
    for count in [139, 141] {
        let mut args = fixture();
        let mut plan: serde_json::Value =
            serde_json::from_slice(&fs::read(&args.plan).unwrap()).unwrap();
        if count == 139 {
            plan["targets"].as_array_mut().unwrap().pop();
        } else {
            let mut additional = plan["targets"][0].clone();
            additional["channel_id"] = json!(Uuid::from_u128(9000));
            additional["slack_channel_id"] = json!("C00000999");
            plan["targets"].as_array_mut().unwrap().push(additional);
        }
        let bytes = serde_json::to_vec(&plan).unwrap();
        fs::write(&args.plan, &bytes).unwrap();
        args.plan_sha256 = hash(&bytes);
        assert!(load_context_for_mode(&args, Some(MODE)).is_err());
    }
}

#[test]
fn cli_requires_bounded_unit_inputs_and_has_no_all_wave_switch() {
    let args = fixture();
    let mut command = vec![
        "slacklogger".to_string(),
        "ledger-import-public".to_string(),
    ];
    for (flag, path, sha_flag, sha) in [
        ("--plan", &args.plan, "--plan-sha256", &args.plan_sha256),
        ("--wave", &args.wave, "--wave-sha256", &args.wave_sha256),
        (
            "--manifest",
            &args.manifest,
            "--manifest-sha256",
            &args.manifest_sha256,
        ),
        ("--pin", &args.pin, "--pin-sha256", &args.pin_sha256),
        (
            "--locators",
            &args.locators,
            "--locators-sha256",
            &args.locators_sha256,
        ),
        ("--roots", &args.roots, "--roots-sha256", &args.roots_sha256),
    ] {
        command.extend([
            flag.into(),
            path.to_str().unwrap().into(),
            sha_flag.into(),
            sha.clone(),
        ]);
    }
    command.extend([
        "--reference-index".into(),
        "1".into(),
        "--unit-index".into(),
        "1".into(),
        "--attempt-id".into(),
        Uuid::from_u128(99).to_string(),
        "--observed-at".into(),
        "2026-10-10T00:00:00Z".into(),
    ]);
    assert!(Cli::try_parse_from(&command).is_ok());
    command.push("--all".into());
    assert!(Cli::try_parse_from(&command).is_err());
    assert!(Cli::try_parse_from(["slacklogger", "ledger-import-public"]).is_err());
}
