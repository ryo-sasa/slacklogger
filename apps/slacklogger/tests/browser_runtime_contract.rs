//! D0 synthetic files only. These contracts require no PostgreSQL or Slack.
//! The parent/operator runs them; writing this file is not execution evidence.
#![cfg(unix)]

use archive_auth::login::LoginConfig;
use serde_json::{Value, json};
use slacklogger::browser_runtime::{RuntimeError, check, login_team_hint};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    net::{Ipv4Addr, TcpListener},
    os::unix::fs::{OpenOptionsExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Command, Output},
};

const CREDENTIALS: &[u8] =
    br#"{"version":1,"client_id":"100000.200000","client_secret":"synthetic-secret"}"#;
const DATABASE: &[u8] =
    b"postgres://synthetic_reader:synthetic-password@127.0.0.1:1/synthetic_db\n";

struct Fixture {
    root: PathBuf,
    config: PathBuf,
    database: PathBuf,
    cursor: PathBuf,
    credentials: PathBuf,
    document: Value,
}

impl Fixture {
    fn new() -> Self {
        // Canonicalize the parent-created temporary directory on macOS, where
        // std::env::temp_dir() can contain the /var -> /private/var alias.
        let root =
            std::env::temp_dir().join(format!("browser-runtime-d0-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let root = root.canonicalize().unwrap();
        let database = root.join("database.txt");
        let cursor = root.join("cursor.txt");
        let credentials = root.join("credentials.json");
        let config = root.join("settings.json");
        private_write(&database, DATABASE);
        private_write(&cursor, format!("{}\n", "ab".repeat(32)).as_bytes());
        private_write(&credentials, CREDENTIALS);
        let document = json!({
            "version": 1,
            "public_origin": "https://example.invalid",
            "listen_port": 18083,
            "database_url_file": database,
            "cursor_key_file": cursor,
            "slack_credentials_file": credentials,
            "allowed_identities": [{"team_id": "T123ABC", "user_id": "U123ABC"}]
        });
        let fixture = Self {
            root,
            config,
            database,
            cursor,
            credentials,
            document,
        };
        fixture.save();
        fixture
    }

    fn save(&self) {
        private_write(&self.config, &serde_json::to_vec(&self.document).unwrap());
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_slacklogger-web"));
        // Never change the test runner's environment or inherit real PG config.
        command.env_clear().arg("--config").arg(&self.config);
        command
    }

    fn check(&self) -> Output {
        self.command().arg("check").output().unwrap()
    }

    fn accepted(&self) {
        let output = self.check();
        assert!(output.status.success(), "synthetic configuration rejected");
        assert_eq!(output.stdout, b"browser_check_ok\n");
        assert!(output.stderr.is_empty());
    }

    fn rejected(&self) {
        assert_rejected(self.check());
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        // Only our UUID-scoped generated fixture directory is removed.
        let _ = fs::remove_dir_all(&self.root);
    }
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

fn assert_rejected(output: Output) {
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(matches!(
        output.stderr.as_slice(),
        b"browser_configuration_invalid\n"
            | b"browser_file_invalid\n"
            | b"browser_environment_invalid\n"
            | b"browser_arguments_invalid\n"
    ));
}

#[test]
fn check_is_offline_even_when_its_listen_port_is_already_occupied() {
    let mut fixture = Fixture::new();
    // This synthetic witness is IPv4 loopback only. check must succeed without
    // binding it, connecting to the unavailable DB port, or contacting Slack.
    let witness = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    witness.set_nonblocking(true).unwrap();
    fixture.document["listen_port"] = json!(witness.local_addr().unwrap().port());
    fixture.save();
    fixture.accepted();
    assert_eq!(
        witness.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn checked_config_has_only_an_ipv4_loopback_bind_address() {
    let fixture = Fixture::new();
    // This one library-only assertion also verifies fail-closed ambient-env
    // handling if the test runner itself has inherited PG settings.
    match check(&fixture.config) {
        Ok(config) => {
            assert_eq!(*config.listen_address().ip(), Ipv4Addr::LOCALHOST);
            assert_eq!(config.listen_address().port(), 18083);
        }
        Err(RuntimeError::Environment) => {
            assert!(
                std::env::vars_os().any(|(name, _)| name.as_encoded_bytes().starts_with(b"PG"))
            );
            fixture.accepted();
        }
        Err(_) => panic!("synthetic configuration rejected"),
    }
}

#[test]
fn strict_settings_reject_missing_unknown_duplicate_and_malformed_fields() {
    let mut fixture = Fixture::new();
    let original = fixture.document.clone();
    for key in [
        "version",
        "public_origin",
        "listen_port",
        "database_url_file",
        "cursor_key_file",
        "slack_credentials_file",
        "allowed_identities",
    ] {
        fixture.document = original.clone();
        fixture.document.as_object_mut().unwrap().remove(key);
        fixture.save();
        fixture.rejected();
    }
    for (key, value) in [
        ("version", json!(2)),
        ("listen_port", json!(0)),
        ("listen_port", json!(65536)),
        ("listen_port", json!("18083")),
        ("session_ttl_seconds", json!(0)),
        ("session_ttl_seconds", json!(86401)),
        ("session_ttl_seconds", Value::Null),
        ("listen_host", json!("0.0.0.0")),
        ("production_auth", json!(false)),
        ("fake_provider", json!(true)),
    ] {
        fixture.document = original.clone();
        fixture.document[key] = value;
        fixture.save();
        fixture.rejected();
    }
    fixture.document = original;
    let encoded = serde_json::to_string(&fixture.document).unwrap();
    for suffix in [
        ",\"version\":1}",
        ",\"listen_port\":18083}",
        ",\"session_ttl_seconds\":3600,\"session_ttl_seconds\":3600}",
    ] {
        private_write(
            &fixture.config,
            format!("{}{suffix}", &encoded[..encoded.len() - 1]).as_bytes(),
        );
        fixture.rejected();
    }
    for bytes in [b"{".as_slice(), b"[]", b"null", b"\xff", b"{}{}"] {
        private_write(&fixture.config, bytes);
        fixture.rejected();
    }
}

#[test]
fn public_origin_is_canonical_external_https_only() {
    let mut fixture = Fixture::new();
    for origin in [
        "http://example.invalid",
        "https://localhost",
        "https://127.0.0.1",
        "https://[::1]",
        "https://127.1",
        "https://example.123",
        "https://example.0x7f",
        "https://xn--a.example",
        "https://test.localhost",
        "https://test.local",
        "https://EXAMPLE.invalid",
        "https://example.invalid:443",
        "https://example.invalid:0",
        "https://example.invalid:0443",
        "https://user@example.invalid",
        "https://example.invalid/path",
        "https://example.invalid?token=synthetic",
        "https://example.invalid#synthetic",
        "https://example.invalid//",
        "https://example.invalid/../",
        "https://example.invalid.",
    ] {
        fixture.document["public_origin"] = json!(origin);
        fixture.save();
        fixture.rejected();
    }
    for origin in ["https://example.invalid/", "https://example.invalid:8443"] {
        fixture.document["public_origin"] = json!(origin);
        fixture.save();
        fixture.accepted();
    }
}

#[test]
fn workspace_hint_requires_exactly_one_unique_allowed_team() {
    let mut login = LoginConfig::default();
    assert_eq!(login_team_hint(&login), None);

    login
        .allowed_identities
        .insert(("T123ABC".into(), "U123ABC".into()));
    assert_eq!(login_team_hint(&login), Some("T123ABC"));

    login
        .allowed_identities
        .insert(("T123ABC".into(), "W456DEF".into()));
    assert_eq!(login_team_hint(&login), Some("T123ABC"));

    login
        .allowed_identities
        .insert(("T456DEF".into(), "U123ABC".into()));
    assert_eq!(login_team_hint(&login), None);

    login
        .allowed_identities
        .insert(("T456DEF".into(), "U789GHI".into()));
    assert_eq!(login_team_hint(&login), None);
    assert_eq!(login.allowed_identities.len(), 4);
}

#[test]
fn identities_are_explicit_bounded_nonempty_unique_pairs() {
    let mut fixture = Fixture::new();
    for identities in [
        json!([]),
        json!([{"team_id":"*", "user_id":"*"}]),
        json!([{"team_id":"T123ABC", "user_id":"U123ABC", "admin":true}]),
        json!([{"team_id":"T123ABC"}]),
        json!([{"team_id":"T123ABC", "user_id":"U123ABC"},
               {"team_id":"T123ABC", "user_id":"U123ABC"}]),
        json!([{"team_id":"T123ABC", "user_id":"u123abc"}]),
        json!([{"team_id":"T123ABC", "user_id":format!("U{}", "A".repeat(64))}]),
    ] {
        fixture.document["allowed_identities"] = identities;
        fixture.save();
        fixture.rejected();
    }
    fixture.document["allowed_identities"] = json!([
        {"team_id":"T123ABC", "user_id":"U123ABC"},
        {"team_id":"T456DEF", "user_id":"U123ABC"},
        {"team_id":"T123ABC", "user_id":"W123ABC"}
    ]);
    fixture.document["session_ttl_seconds"] = json!(86400);
    fixture.save();
    fixture.accepted();
    let encoded = serde_json::to_string(&fixture.document).unwrap().replace(
        "\"team_id\":\"T123ABC\"",
        "\"team_id\":\"T123ABC\",\"team_id\":\"T123ABC\"",
    );
    private_write(&fixture.config, encoded.as_bytes());
    fixture.rejected();
}

#[test]
fn workspace_admission_requires_explicit_version_and_exclusive_team_setting() {
    let mut fixture = Fixture::new();
    fixture.document["version"] = json!(2);
    fixture
        .document
        .as_object_mut()
        .unwrap()
        .remove("allowed_identities");
    fixture.document["allowed_team"] = json!("T123ABC");
    fixture.save();
    fixture.accepted();
    let original = fixture.document.clone();
    for (key, value) in [
        ("version", json!(1)),
        ("version", json!(3)),
        ("allowed_team", json!("*")),
        ("allowed_team", json!("T")),
        ("allowed_team", json!("t123abc")),
        ("allowed_team", Value::Null),
        ("allowed_identities", json!([])),
        (
            "allowed_identities",
            json!([{"team_id":"T123ABC","user_id":"U123ABC"}]),
        ),
    ] {
        fixture.document = original.clone();
        fixture.document[key] = value;
        fixture.save();
        fixture.rejected();
    }
    let login = LoginConfig {
        allowed_teams: ["T123ABC".into()].into(),
        ..LoginConfig::default()
    };
    assert_eq!(login_team_hint(&login), Some("T123ABC"));
}

#[test]
fn database_transport_cannot_fall_back_to_dns_queries_or_ambient_credentials() {
    let fixture = Fixture::new();
    for database in [
        "postgres://synthetic_reader:pw@localhost:5432/synthetic_db",
        "postgres://synthetic_reader:pw@192.0.2.1:5432/synthetic_db",
        "postgres://synthetic_reader:pw@0.0.0.0:5432/synthetic_db",
        "postgres://synthetic_reader:pw@[::]:5432/synthetic_db",
        "postgres://synthetic_reader@127.0.0.1:5432/synthetic_db",
        "postgres://synthetic_reader:pw@127.0.0.1/synthetic_db",
        "postgres://synthetic_reader:pw@127.0.0.1:0/synthetic_db",
        "postgres://synthetic_reader:pw@127.0.0.1:5432/",
        "postgres:///synthetic_db?service=synthetic",
        "postgres://synthetic_reader:pw@127.0.0.1:5432/synthetic_db?host=192.0.2.1",
        "postgres://synthetic_reader:pw@127.0.0.1:5432/synthetic_db?passfile=/synthetic",
        "postgres://synthetic_reader:pw@127.0.0.1:5432/synthetic_db?options=synthetic",
        "postgres://synthetic_reader:pw@127.0.0.1:5432/synthetic_db#synthetic",
        "postgres://synthetic_reader:pw@%2Fsynthetic%2F..%2Fsocket:5432/synthetic_db",
        "postgres://synthetic_reader:%00@127.0.0.1:5432/synthetic_db",
        "postgres://synthetic_reader:%zz@127.0.0.1:5432/synthetic_db",
        "mysql://synthetic_reader:pw@127.0.0.1:5432/synthetic_db",
        "postgres://synthetic_reader:pw@127.0.0.1:5432/synthetic_db\n\n",
    ] {
        private_write(&fixture.database, database.as_bytes());
        fixture.rejected();
    }
    for database in [
        "postgresql://synthetic_reader:@127.0.0.1:1/synthetic_db",
        "postgres://synthetic_reader:pw@[::1]:1/synthetic_db",
        "postgres://synthetic_reader:synthetic%3Apassword%40value@127.0.0.1:1/synthetic_db",
        "postgres://synthetic_reader:@%2Fsynthetic%2Fnonexistent_socket:5432/synthetic_db",
    ] {
        private_write(&fixture.database, database.as_bytes());
        fixture.accepted();
    }
    for variable in [
        "PGHOST",
        "PGPASSWORD",
        "PGPASSFILE",
        "PGSERVICE",
        "PGSERVICEFILE",
        "PGOPTIONS",
        "PGSSLROOTCERT",
        "PGDATABASE",
    ] {
        let output = fixture
            .command()
            .env(variable, "synthetic-sensitive-value")
            .arg("check")
            .output()
            .unwrap();
        assert_eq!(output.stderr, b"browser_environment_invalid\n");
        assert_rejected(output);
    }
    // Generic env URLs/tokens cannot replace any explicit file, either.
    fs::remove_file(&fixture.database).unwrap();
    assert_rejected(
        fixture
            .command()
            .env("DATABASE_URL", "synthetic-sensitive-value")
            .arg("check")
            .output()
            .unwrap(),
    );
}

#[test]
fn every_input_obeys_permissions_size_type_and_link_policy() {
    let fixture = Fixture::new();
    for path in [
        &fixture.config,
        &fixture.database,
        &fixture.cursor,
        &fixture.credentials,
    ] {
        let saved = fs::read(path).unwrap();
        for mode in [0o644, 0o400, 0o660, 0o1600] {
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
            fixture.rejected();
        }
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
        let hard = fixture.root.join("hardlink");
        fs::hard_link(path, &hard).unwrap();
        fixture.rejected();
        fs::remove_file(&hard).unwrap();
        let original = fixture.root.join("original");
        fs::rename(path, &original).unwrap();
        fixture.rejected();
        symlink(&original, path).unwrap();
        fixture.rejected();
        fs::remove_file(path).unwrap();
        fs::create_dir(path).unwrap();
        fixture.rejected();
        fs::remove_dir(path).unwrap();
        fs::rename(&original, path).unwrap();
        private_write(path, &[]);
        fixture.rejected();
        private_write(path, &vec![b'x'; 128 * 1024 + 1]);
        fixture.rejected();
        private_write(path, &saved);
    }
    fixture.accepted();
}

#[test]
fn relative_non_normalized_and_ancestor_symlink_paths_are_rejected() {
    let mut fixture = Fixture::new();
    for key in [
        "database_url_file",
        "cursor_key_file",
        "slack_credentials_file",
    ] {
        let original = fixture.document[key].clone();
        fixture.document[key] = json!("relative-synthetic-file");
        fixture.save();
        fixture.rejected();
        fixture.document[key] = original;
    }
    let alias = fixture.root.join("alias");
    symlink(&fixture.root, &alias).unwrap();
    fixture.document["database_url_file"] = json!(alias.join("database.txt"));
    fixture.save();
    fixture.rejected();
    fixture.document["database_url_file"] =
        json!(format!("{}/./database.txt", fixture.root.display()));
    fixture.save();
    fixture.rejected();
    fixture.document["database_url_file"] = json!(fixture.database);
    fixture.save();
    assert_rejected(
        Command::new(env!("CARGO_BIN_EXE_slacklogger-web"))
            .env_clear()
            .current_dir(&fixture.root)
            .args(["--config", "settings.json", "check"])
            .output()
            .unwrap(),
    );
    assert_rejected(
        Command::new(env!("CARGO_BIN_EXE_slacklogger-web"))
            .env_clear()
            .arg("--config")
            .arg(alias.join("settings.json"))
            .arg("check")
            .output()
            .unwrap(),
    );
}

#[test]
fn cursor_and_slack_credentials_are_strict_and_never_echoed() {
    let fixture = Fixture::new();
    for cursor in [
        "AB".repeat(32),
        "ab".repeat(31),
        "ab".repeat(33),
        format!("{}\r\n", "ab".repeat(32)),
        format!("{}\n\n", "ab".repeat(32)),
        format!(" {}", "ab".repeat(32)),
    ] {
        private_write(&fixture.cursor, cursor.as_bytes());
        fixture.rejected();
    }
    private_write(&fixture.cursor, "ab".repeat(32).as_bytes());
    fixture.accepted();
    for credentials in [
        br#"{"version":1,"client_id":"100000.200000","client_secret":"synthetic-secret","extra":true}"#.as_slice(),
        br#"{"version":1,"client_id":"100000.200000","client_secret":"synthetic-secret","client_secret":"synthetic-secret"}"#,
        br#"{"version":2,"client_id":"100000.200000","client_secret":"synthetic-secret"}"#,
        br#"{"version":1,"client_id":"100000.200000","client_secret":"short"}"#,
        br#"{"version":1,"client_id":"100000.200000","client_secret":"xoxb-synthetic-token"}"#,
    ] {
        private_write(&fixture.credentials, credentials);
        fixture.rejected();
    }
}

#[test]
fn executable_has_no_implicit_action_or_credentials_and_redacts_cli_errors() {
    let fixture = Fixture::new();
    assert_rejected(fixture.command().output().unwrap());
    for args in [
        vec!["check"],
        vec!["serve"],
        vec!["--token", "synthetic-sensitive-value"],
        vec!["--fake-provider", "synthetic-sensitive-value"],
        vec!["synthetic-sensitive-value"],
    ] {
        assert_rejected(
            Command::new(env!("CARGO_BIN_EXE_slacklogger-web"))
                .env_clear()
                .args(args)
                .output()
                .unwrap(),
        );
    }
    for flag in ["--help", "--version"] {
        let output = Command::new(env!("CARGO_BIN_EXE_slacklogger-web"))
            .env_clear()
            .arg(flag)
            .output()
            .unwrap();
        assert!(output.status.success());
        assert!(!output.stdout.is_empty());
        assert!(output.stderr.is_empty());
    }
    for error in [
        RuntimeError::Configuration,
        RuntimeError::File,
        RuntimeError::Environment,
        RuntimeError::Database,
        RuntimeError::Admission,
        RuntimeError::Provider,
        RuntimeError::Listener,
        RuntimeError::Signal,
        RuntimeError::Shutdown,
    ] {
        assert!(!format!("{error:?} {error}").contains("synthetic"));
    }
}

#[test]
fn ai_session_settings_are_explicit_and_bounded() {
    let mut fixture = Fixture::new();
    let original = fixture.document.clone();
    let principal = "6f0c7c1e-3f1a-4c2e-9a51-0b1c2d3e4f50";
    for ttl in [172_800_u64, 7_776_000] {
        fixture.document = original.clone();
        fixture.document["ai_session"] = json!({"ttl_seconds": ttl, "principals": [principal]});
        fixture.save();
        fixture.accepted();
    }
    let too_many: Vec<String> = (1..=65_u128)
        .map(|value| uuid::Uuid::from_u128(value).hyphenated().to_string())
        .collect();
    for value in [
        json!({"ttl_seconds": 172_799, "principals": [principal]}),
        json!({"ttl_seconds": 7_776_001, "principals": [principal]}),
        json!({"ttl_seconds": 604_800, "principals": []}),
        json!({"ttl_seconds": 604_800, "principals": too_many}),
        json!({"ttl_seconds": 604_800, "principals": [principal.to_uppercase()]}),
        json!({"ttl_seconds": 604_800, "principals": ["00000000-0000-0000-0000-000000000000"]}),
        json!({"ttl_seconds": 604_800, "principals": [principal, principal]}),
        json!({"ttl_seconds": 604_800, "principals": ["not-a-uuid"]}),
        json!({"ttl_seconds": 604_800, "principals": [principal], "extra": true}),
        json!({"principals": [principal]}),
        json!({"ttl_seconds": 604_800}),
        json!({"ttl_seconds": "604800", "principals": [principal]}),
        json!(true),
    ] {
        fixture.document = original.clone();
        fixture.document["ai_session"] = value;
        fixture.save();
        fixture.rejected();
    }
}

#[test]
fn attachment_settings_are_explicit_bounded_and_not_opened_by_check() {
    let mut fixture = Fixture::new();
    // Neither the object root nor the key exists: check stays offline.
    let object_root = fixture.root.join("absent-objects");
    let identity = json!({"identity_file": fixture.root.join("absent-identity")});
    let openbao = json!({"openbao": {
        "address": "http://127.0.0.1:1", "mount": "synthetic", "path": "attachments/service",
        "field": "identity", "token_file": fixture.root.join("absent-token")
    }});
    for key in [&identity, &openbao] {
        fixture.document["attachments"] = json!({"object_root": object_root, "key": key});
        fixture.save();
        fixture.accepted();
    }
    fixture.document["attachments"] = json!({
        "object_root": object_root, "key": identity, "max_plaintext_bytes": 4_u64 << 30
    });
    fixture.save();
    fixture.accepted();
    for invalid in [
        json!({}),
        json!({"object_root": object_root}),
        json!({"key": identity}),
        json!({"object_root": "relative", "key": identity}),
        json!({"object_root": "/synthetic/../objects", "key": identity}),
        json!({"object_root": object_root, "key": {"identity_file": "relative"}}),
        json!({"object_root": object_root, "key": {}}),
        json!({"object_root": object_root, "key": identity, "unknown": 1}),
        json!({"object_root": object_root, "key": identity, "max_plaintext_bytes": 0}),
        json!({"object_root": object_root, "key": identity,
               "max_plaintext_bytes": (4_u64 << 30) + 1}),
        json!({"object_root": object_root, "key": {"openbao": {
            "address": "http://example.invalid:1", "mount": "synthetic",
            "path": "attachments", "field": "identity",
            "token_file": fixture.root.join("absent-token")
        }}}),
    ] {
        fixture.document["attachments"] = invalid;
        fixture.save();
        fixture.rejected();
    }
}
