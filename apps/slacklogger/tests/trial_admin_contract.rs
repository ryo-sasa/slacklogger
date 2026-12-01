//! Offline, synthetic CLI contracts. Parent supplies an approved existing TMPDIR
//! beneath an `opencode` directory and owns execution. No DB command is invoked.
#![cfg(unix)]

use serde_json::{Value, json};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Command, Output},
};

struct Fixture {
    root: PathBuf,
    config: PathBuf,
    database: PathBuf,
    document: Value,
}

impl Fixture {
    fn new() -> Self {
        // Never fall back to the system temp directory or infer a DB fixture.
        let supplied = PathBuf::from(std::env::var_os("TMPDIR").expect("approved TMPDIR required"));
        assert!(supplied.is_absolute(), "absolute approved TMPDIR required");
        let parent = supplied
            .canonicalize()
            .expect("existing approved TMPDIR required");
        assert!(
            parent
                .ancestors()
                .any(|p| p.file_name().is_some_and(|n| n == "opencode")),
            "OpenCode TMPDIR required"
        );
        let root = parent.join(format!("trial-admin-contract-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let config = root.join("settings.json");
        let database = root.join("database.txt");
        private_write(
            &database,
            b"postgres://synthetic_manager:synthetic-not-a-secret@127.0.0.1:1/synthetic_db\n",
        );
        let document = json!({
            "version": 1,
            "database_url_file": database,
            "spec": {
                "scope": {
                    "workspace_id": uuid::Uuid::from_u128(1),
                    "slack_team_id": "TTEST",
                    "channel_id": uuid::Uuid::from_u128(2),
                    "slack_channel_id": "CTEST",
                    "viewers": [{
                        "principal_id": uuid::Uuid::from_u128(3),
                        "identity_link_id": uuid::Uuid::from_u128(4),
                        "slack_user_id": "UTEST"
                    }]
                },
                "collection_action": "require_enabled",
                "freshness_seconds": 600,
                "interval_seconds": 120
            }
        });
        let fixture = Self {
            root,
            config,
            database,
            document,
        };
        fixture.save();
        fixture
    }

    fn save(&self) {
        private_write(&self.config, &serde_json::to_vec(&self.document).unwrap());
    }

    fn command(&self) -> Command {
        let mut command = binary();
        command.arg("--config").arg(&self.config);
        command
    }

    fn accepted(&self) {
        let output = self.command().arg("check").output().unwrap();
        assert!(
            output.status.success(),
            "synthetic offline configuration rejected"
        );
        assert_eq!(output.stdout, b"trial_check_ok\n");
        assert!(output.stderr.is_empty());
    }

    fn rejected(&self, code: &str) {
        assert_rejected(self.command().arg("check").output().unwrap(), 1, code);
    }

    fn legacy_document(&self) -> Value {
        json!({
            "version": 1,
            "database_identity_id": uuid::Uuid::from_u128(5),
            "scope": self.document["spec"]["scope"],
            "source": "slack-k22-owner-refresh",
            "generation": 7,
            "state": "active",
            "checked_at": "2026-01-01T00:00:00.123456Z",
            "fresh_until": "2026-01-01T00:10:00.123456Z"
        })
    }

    fn legacy_output(&self, command: &str, path: &Path) -> Output {
        self.command()
            .arg(command)
            .arg("--legacy-expectation")
            .arg(path)
            .output()
            .unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn binary() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_slacklogger-trial-admin"));
    command.env_clear();
    command
}

fn private_write(path: &Path, bytes: &[u8]) {
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .unwrap();
    file.write_all(bytes).unwrap();
}

fn assert_rejected(output: Output, status: i32, code: &str) {
    assert_eq!(output.status.code(), Some(status));
    assert!(output.stdout.is_empty(), "failure emitted nonempty stdout");
    assert_eq!(output.stderr, format!("{code}\n").as_bytes());
}

#[test]
fn check_is_offline_and_accepts_only_explicit_single_viewer_configuration() {
    let mut fixture = Fixture::new();
    fixture.accepted();
    fixture.document["spec"]["collection_action"] = json!("enable_messages");
    fixture.document["spec"]["scope"]["viewers"][0]["slack_user_id"] = json!("WTEST");
    fixture.save();
    for database in [
        "postgres://synthetic_manager:@[::1]:1/synthetic_db",
        "postgres://synthetic_manager:@%2Fsynthetic%2Fnonexistent_socket:1/synthetic_db",
    ] {
        private_write(&fixture.database, database.as_bytes());
        fixture.accepted();
    }
    // Checking succeeds without a reachable DB, browser credentials or Slack token.
    for (freshness, interval) in [
        (60, 1),
        (600, 120),
        (3600, 3599),
        (259_200, 172_800),
        (604_800, 604_799),
    ] {
        fixture.document["spec"]["freshness_seconds"] = json!(freshness);
        fixture.document["spec"]["interval_seconds"] = json!(interval);
        fixture.save();
        fixture.accepted();
    }
}

#[test]
fn version_one_requires_all_fields_and_rejects_unknown_nested_fields() {
    let mut fixture = Fixture::new();
    let original = fixture.document.clone();
    for (object, field) in [
        ("", "version"),
        ("", "database_url_file"),
        ("", "spec"),
        ("/spec", "scope"),
        ("/spec", "collection_action"),
        ("/spec", "freshness_seconds"),
        ("/spec", "interval_seconds"),
        ("/spec/scope", "workspace_id"),
        ("/spec/scope", "slack_team_id"),
        ("/spec/scope", "channel_id"),
        ("/spec/scope", "slack_channel_id"),
        ("/spec/scope", "viewers"),
        ("/spec/scope/viewers/0", "principal_id"),
        ("/spec/scope/viewers/0", "identity_link_id"),
        ("/spec/scope/viewers/0", "slack_user_id"),
    ] {
        fixture.document = original.clone();
        fixture
            .document
            .pointer_mut(object)
            .unwrap()
            .as_object_mut()
            .unwrap()
            .remove(field);
        fixture.save();
        fixture.rejected("trial_configuration_invalid");
    }
    for object in ["", "/spec", "/spec/scope", "/spec/scope/viewers/0"] {
        fixture.document = original.clone();
        fixture.document.pointer_mut(object).unwrap()["synthetic-sensitive-unknown"] = json!(true);
        fixture.save();
        fixture.rejected("trial_configuration_invalid");
    }
    for (field, value) in [
        ("database_url", json!("synthetic-sensitive-connection")),
        ("slack_token_file", json!("/synthetic/never-open")),
        ("discover_identities", json!(true)),
        ("force", json!(true)),
    ] {
        fixture.document = original.clone();
        fixture.document[field] = value;
        fixture.save();
        fixture.rejected("trial_configuration_invalid");
    }
}

#[test]
fn duplicate_fields_and_non_json_never_echo_input() {
    let fixture = Fixture::new();
    let encoded = serde_json::to_string(&fixture.document).unwrap();
    for (needle, replacement) in [
        ("\"version\":1", "\"version\":1,\"version\":1"),
        (
            "\"freshness_seconds\":600",
            "\"freshness_seconds\":600,\"freshness_seconds\":600",
        ),
        (
            "\"slack_team_id\":\"TTEST\"",
            "\"slack_team_id\":\"TTEST\",\"slack_team_id\":\"TTEST\"",
        ),
        (
            "\"slack_user_id\":\"UTEST\"",
            "\"slack_user_id\":\"UTEST\",\"slack_user_id\":\"UTEST\"",
        ),
    ] {
        assert!(encoded.contains(needle));
        private_write(
            &fixture.config,
            encoded.replacen(needle, replacement, 1).as_bytes(),
        );
        fixture.rejected("trial_configuration_invalid");
    }
    for bytes in [
        b"{".as_slice(),
        b"[]",
        b"null",
        b"\xff",
        b"{}{}",
        b"synthetic-sensitive-input",
    ] {
        private_write(&fixture.config, bytes);
        fixture.rejected("trial_configuration_invalid");
    }
}

#[test]
fn trial_rejects_wildcards_multiple_viewers_invalid_ids_and_unbounded_schedules() {
    let mut fixture = Fixture::new();
    let original = fixture.document.clone();
    let viewer = original["spec"]["scope"]["viewers"][0].clone();
    for (pointer, value) in [
        ("/version", json!(2)),
        ("/version", json!("1")),
        ("/spec/collection_action", json!("enable_all")),
        ("/spec/collection_action", Value::Null),
        ("/spec/freshness_seconds", json!(59)),
        ("/spec/freshness_seconds", json!(604801)),
        ("/spec/interval_seconds", json!(0)),
        ("/spec/interval_seconds", json!(600)),
        ("/spec/interval_seconds", json!(601)),
        ("/spec/interval_seconds", json!(-1)),
        ("/spec/interval_seconds", json!(1.5)),
        ("/spec/scope/workspace_id", json!(uuid::Uuid::nil())),
        ("/spec/scope/channel_id", json!(uuid::Uuid::nil())),
        ("/spec/scope/slack_team_id", json!("*")),
        ("/spec/scope/slack_channel_id", json!("GPRIVATE")),
        ("/spec/scope/viewers", json!([])),
        ("/spec/scope/viewers", json!([viewer.clone(), viewer])),
        (
            "/spec/scope/viewers/0/principal_id",
            json!(uuid::Uuid::nil()),
        ),
        (
            "/spec/scope/viewers/0/identity_link_id",
            json!(uuid::Uuid::nil()),
        ),
        ("/spec/scope/viewers/0/slack_user_id", json!("U*")),
        ("/spec/scope/viewers/0/slack_user_id", json!("utest")),
    ] {
        fixture.document = original.clone();
        *fixture.document.pointer_mut(pointer).unwrap() = value;
        fixture.save();
        fixture.rejected("trial_configuration_invalid");
    }
    // Distinct otherwise-valid viewers are still outside the one-person contract.
    fixture.document = original;
    let mut other = fixture.document["spec"]["scope"]["viewers"][0].clone();
    other["principal_id"] = json!(uuid::Uuid::from_u128(5));
    other["identity_link_id"] = json!(uuid::Uuid::from_u128(6));
    other["slack_user_id"] = json!("WOTHER");
    fixture.document["spec"]["scope"]["viewers"]
        .as_array_mut()
        .unwrap()
        .push(other);
    fixture.save();
    fixture.rejected("trial_configuration_invalid");
}

#[test]
fn configuration_and_database_files_require_private_single_link_regular_files() {
    for settings in [true, false] {
        let fixture = Fixture::new();
        let path = if settings {
            &fixture.config
        } else {
            &fixture.database
        };
        for mode in [0o400, 0o640, 0o644, 0o660, 0o1600] {
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
            fixture.rejected("trial_file_invalid");
        }
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
        fixture.accepted();
        let alias = fixture.root.join("hardlink");
        fs::hard_link(path, &alias).unwrap();
        fixture.rejected("trial_file_invalid");
        fs::remove_file(&alias).unwrap();
        fixture.accepted();
        let renamed = fixture.root.join("renamed");
        fs::rename(path, &renamed).unwrap();
        symlink(&renamed, path).unwrap();
        fixture.rejected("trial_file_invalid");
        fs::remove_file(path).unwrap();
        fs::create_dir(path).unwrap();
        fixture.rejected("trial_file_invalid");
    }
}

#[test]
fn relative_non_normalized_and_ancestor_symlink_paths_are_rejected() {
    let mut fixture = Fixture::new();
    for path in [
        "synthetic-relative-config.json".to_owned(),
        format!("{}/./settings.json", fixture.root.display()),
        format!("{}//settings.json", fixture.root.display()),
    ] {
        assert_rejected(
            binary()
                .args(["--config", &path, "check"])
                .output()
                .unwrap(),
            1,
            "trial_file_invalid",
        );
    }
    let alias = fixture.root.join("ancestor");
    symlink(&fixture.root, &alias).unwrap();
    assert_rejected(
        binary()
            .arg("--config")
            .arg(alias.join("settings.json"))
            .arg("check")
            .output()
            .unwrap(),
        1,
        "trial_file_invalid",
    );
    for path in [PathBuf::from("database.txt"), alias.join("database.txt")] {
        fixture.document["database_url_file"] = json!(path);
        fixture.save();
        fixture.rejected("trial_file_invalid");
    }
}

#[test]
fn bounded_files_and_local_only_connection_parser_fail_closed() {
    let fixture = Fixture::new();
    let mut bytes = serde_json::to_vec(&fixture.document).unwrap();
    bytes.resize(128 * 1024, b' ');
    private_write(&fixture.config, &bytes);
    fixture.accepted();
    bytes.push(b' ');
    private_write(&fixture.config, &bytes);
    fixture.rejected("trial_file_invalid");
    fixture.save();
    for bytes in [Vec::new(), vec![b'x'; 8193]] {
        private_write(&fixture.database, &bytes);
        fixture.rejected("trial_file_invalid");
    }
    for connection in [
        "postgres://synthetic_manager:fake@localhost:1/synthetic_db",
        "postgres://synthetic_manager:fake@192.0.2.1:1/synthetic_db",
        "postgres://synthetic_manager:fake@127.0.0.1:1/synthetic_db?sslmode=disable",
        "postgres://synthetic_manager:fake@127.0.0.1:1/synthetic_db#fragment",
        "postgres://synthetic_manager@127.0.0.1:1/synthetic_db",
        "postgres://synthetic_manager:fake@127.0.0.1:0/synthetic_db",
        "service=synthetic-sensitive-service",
    ] {
        private_write(&fixture.database, connection.as_bytes());
        fixture.rejected("trial_configuration_invalid");
    }
}

#[test]
fn ambient_postgres_settings_and_implicit_or_unknown_commands_are_rejected() {
    let fixture = Fixture::new();
    for name in [
        "PGHOST",
        "PGPASSWORD",
        "PGSERVICE",
        "PGPASSFILE",
        "PGSYNTHETIC",
    ] {
        assert_rejected(
            fixture
                .command()
                .env(name, "synthetic-sensitive-value")
                .arg("check")
                .output()
                .unwrap(),
            1,
            "trial_environment_invalid",
        );
    }
    for arguments in [
        vec![],
        vec!["check"],
        vec!["--config", "synthetic-sensitive-path"],
        vec!["--config", "synthetic-sensitive-path", "discover"],
        vec!["--config", "synthetic-sensitive-path", "apply", "--force"],
        vec!["--config", "synthetic-sensitive-path", "adopt-legacy"],
        vec![
            "--config",
            "synthetic-sensitive-path",
            "apply",
            "--legacy-expectation",
            "synthetic-path",
        ],
    ] {
        assert_rejected(
            binary().args(arguments).output().unwrap(),
            2,
            "trial_arguments_invalid",
        );
    }
}

#[test]
fn legacy_expectation_is_separate_strict_and_offline() {
    let mut fixture = Fixture::new();
    let path = fixture.root.join("legacy.json");
    let original = fixture.legacy_document();
    private_write(&path, &serde_json::to_vec(&original).unwrap());
    let output = fixture.legacy_output("check", &path);
    assert!(
        output.status.success(),
        "valid offline legacy expectation rejected"
    );
    assert_eq!(output.stdout, b"trial_check_ok\n");
    assert!(output.stderr.is_empty());

    for field in [
        "version",
        "database_identity_id",
        "scope",
        "source",
        "generation",
        "state",
        "checked_at",
        "fresh_until",
    ] {
        let mut missing = original.clone();
        missing.as_object_mut().unwrap().remove(field);
        private_write(&path, &serde_json::to_vec(&missing).unwrap());
        for command in ["check", "adopt-legacy"] {
            assert_rejected(
                fixture.legacy_output(command, &path),
                1,
                "trial_configuration_invalid",
            );
        }
    }
    for object in ["", "/scope", "/scope/viewers/0"] {
        let mut wrong = original.clone();
        wrong.pointer_mut(object).unwrap()["synthetic-sensitive-unknown"] = json!(true);
        private_write(&path, &serde_json::to_vec(&wrong).unwrap());
        assert_rejected(
            fixture.legacy_output("check", &path),
            1,
            "trial_configuration_invalid",
        );
    }
    for (pointer, value) in [
        ("/version", json!(2)),
        ("/database_identity_id", json!(uuid::Uuid::nil())),
        ("/source", json!("slack-membership-sync-v1")),
        ("/source", json!("synthetic-other-legacy")),
        ("/generation", json!(-1)),
        ("/generation", json!(i64::MAX)),
        ("/generation", json!(1.5)),
        ("/state", json!("enabled")),
        ("/checked_at", json!("synthetic-sensitive-invalid")),
        ("/fresh_until", json!("2026-01-01T00:10:00.123456789Z")),
        ("/scope/channel_id", json!(uuid::Uuid::from_u128(6))),
        (
            "/scope/viewers/0/principal_id",
            json!(uuid::Uuid::from_u128(7)),
        ),
    ] {
        let mut wrong = original.clone();
        *wrong.pointer_mut(pointer).unwrap() = value;
        private_write(&path, &serde_json::to_vec(&wrong).unwrap());
        assert_rejected(
            fixture.legacy_output("check", &path),
            1,
            "trial_configuration_invalid",
        );
    }
    private_write(&path, &serde_json::to_vec(&original).unwrap());
    fixture.document["spec"]["collection_action"] = json!("enable_messages");
    fixture.save();
    fixture.accepted(); // Ordinary administration remains unchanged.
    assert_rejected(
        fixture.legacy_output("check", &path),
        1,
        "trial_configuration_invalid",
    );
}

#[test]
fn duplicate_legacy_fields_and_unsafe_observation_files_are_rejected() {
    let fixture = Fixture::new();
    let path = fixture.root.join("legacy.json");
    let original = fixture.legacy_document();
    let encoded = serde_json::to_string(&original).unwrap();
    for (needle, replacement) in [
        ("\"generation\":7", "\"generation\":7,\"generation\":7"),
        (
            "\"source\":\"slack-k22-owner-refresh\"",
            "\"source\":\"slack-k22-owner-refresh\",\"source\":\"slack-k22-owner-refresh\"",
        ),
        (
            "\"slack_team_id\":\"TTEST\"",
            "\"slack_team_id\":\"TTEST\",\"slack_team_id\":\"TTEST\"",
        ),
        (
            "\"slack_user_id\":\"UTEST\"",
            "\"slack_user_id\":\"UTEST\",\"slack_user_id\":\"UTEST\"",
        ),
    ] {
        assert!(encoded.contains(needle));
        private_write(&path, encoded.replacen(needle, replacement, 1).as_bytes());
        assert_rejected(
            fixture.legacy_output("check", &path),
            1,
            "trial_configuration_invalid",
        );
    }
    private_write(&path, encoded.as_bytes());
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    assert_rejected(
        fixture.legacy_output("check", &path),
        1,
        "trial_file_invalid",
    );
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    let alias = fixture.root.join("legacy-link");
    fs::hard_link(&path, &alias).unwrap();
    assert_rejected(
        fixture.legacy_output("check", &path),
        1,
        "trial_file_invalid",
    );
    fs::remove_file(&alias).unwrap();
    symlink(&path, &alias).unwrap();
    assert_rejected(
        fixture.legacy_output("check", &alias),
        1,
        "trial_file_invalid",
    );
    assert_rejected(
        fixture.legacy_output("check", Path::new("legacy.json")),
        1,
        "trial_file_invalid",
    );
    private_write(&path, &vec![b' '; 128 * 1024 + 1]);
    assert_rejected(
        fixture.legacy_output("check", &path),
        1,
        "trial_file_invalid",
    );
}
