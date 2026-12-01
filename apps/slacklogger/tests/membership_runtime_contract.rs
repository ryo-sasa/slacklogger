//! Synthetic offline contracts. Execution belongs to the parent/operator.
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
    token: PathBuf,
    document: Value,
}

impl Fixture {
    fn new() -> Self {
        // Parent supplies an approved TMPDIR; canonicalize macOS /var aliases.
        let root = std::env::temp_dir().join(format!("membership-d0-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let root = root.canonicalize().unwrap();
        let config = root.join("settings.json");
        let database = root.join("database.txt");
        let token = root.join("token.txt");
        private_write(
            &database,
            b"postgres://synthetic_writer:fake@127.0.0.1:1/synthetic_db\n",
        );
        private_write(&token, b"synthetic-not-a-slack-token\n");
        let document = json!({
            "version": 1,
            "database_url_file": database,
            "slack_token_file": token,
            "scopes": [{
                "workspace_id": uuid::Uuid::from_u128(1),
                "slack_team_id": "TTEST",
                "channel_id": uuid::Uuid::from_u128(2),
                "slack_channel_id": "CTEST",
                "viewers": [{
                    "principal_id": uuid::Uuid::from_u128(3),
                    "identity_link_id": uuid::Uuid::from_u128(4),
                    "slack_user_id": "UTEST"
                }]
            }]
        });
        let fixture = Self {
            root,
            config,
            database,
            token,
            document,
        };
        fixture.save();
        fixture
    }

    fn save(&self) {
        private_write(&self.config, &serde_json::to_vec(&self.document).unwrap());
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_slacklogger-membership"));
        command.env_clear().arg("--config").arg(&self.config);
        command
    }

    fn accepted(&self) {
        let output = self.command().arg("check").output().unwrap();
        assert!(output.status.success(), "synthetic configuration rejected");
        assert_eq!(output.stdout, b"membership_check_ok\n");
        assert!(output.stderr.is_empty());
    }

    fn rejected(&self) {
        assert_rejected(self.command().arg("check").output().unwrap());
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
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
        b"membership_arguments_invalid\n"
            | b"membership_configuration_invalid\n"
            | b"membership_file_invalid\n"
            | b"membership_environment_invalid\n"
    ));
}

#[test]
fn check_accepts_only_local_files_without_a_working_db_or_real_provider_token() {
    let mut fixture = Fixture::new();
    fixture.accepted();
    for seconds in [1, 240, 300] {
        fixture.document["acquisition_timeout_seconds"] = json!(seconds);
        fixture.save();
        fixture.accepted();
    }
    for value in [
        "postgres://synthetic_writer:@[::1]:1/synthetic_db",
        "postgres://synthetic_writer:@%2Fsynthetic%2Fmissing_socket:5432/synthetic_db",
    ] {
        private_write(&fixture.database, value.as_bytes());
        fixture.accepted();
    }
}

#[test]
fn settings_allow_one_mib_but_reject_even_one_extra_byte() {
    let fixture = Fixture::new();
    let mut bytes = serde_json::to_vec(&fixture.document).unwrap();
    bytes.resize(1024 * 1024, b' ');
    private_write(&fixture.config, &bytes);
    fixture.accepted();
    bytes.push(b' ');
    private_write(&fixture.config, &bytes);
    fixture.rejected();
}

#[test]
fn strict_version_one_schema_rejects_missing_unknown_duplicate_and_malformed_fields() {
    let mut fixture = Fixture::new();
    let original = fixture.document.clone();
    for key in ["version", "database_url_file", "slack_token_file", "scopes"] {
        fixture.document = original.clone();
        fixture.document.as_object_mut().unwrap().remove(key);
        fixture.save();
        fixture.rejected();
    }
    for (key, value) in [
        ("version", json!(2)),
        ("version", json!("1")),
        ("acquisition_timeout_seconds", json!(0)),
        ("acquisition_timeout_seconds", json!(301)),
        ("acquisition_timeout_seconds", Value::Null),
        ("fake_provider", json!(true)),
        ("configure", json!(true)),
        ("membership_ttl_seconds", json!(600)),
        ("interval_seconds", json!(120)),
        ("database_url", json!("synthetic-sensitive-value")),
        ("slack_token", json!("synthetic-sensitive-value")),
        (
            "method_minimum_intervals_ms",
            json!([250, 1500, 1500, 750, 1500, 1500, 1500, 750]),
        ),
        ("method_minimum_intervals_ms", Value::Null),
    ] {
        fixture.document = original.clone();
        fixture.document[key] = value;
        fixture.save();
        fixture.rejected();
    }
    let encoded = serde_json::to_string(&original).unwrap();
    private_write(
        &fixture.config,
        format!("{},\"version\":1}}", &encoded[..encoded.len() - 1]).as_bytes(),
    );
    fixture.rejected();
    for bytes in [b"{".as_slice(), b"[]", b"null", b"\xff", b"{}{}"] {
        private_write(&fixture.config, bytes);
        fixture.rejected();
    }
}

#[test]
fn scope_targets_are_explicit_unique_and_bounded_but_principals_can_span_channels() {
    let mut fixture = Fixture::new();
    let scope = fixture.document["scopes"][0].clone();
    fixture.document["scopes"] = json!([]);
    fixture.save();
    fixture.rejected();
    fixture.document["scopes"] = json!([scope.clone(), scope.clone()]);
    fixture.save();
    fixture.rejected();
    // A different viewer list does not turn a duplicate target into a new scope.
    fixture.document["scopes"][1]["viewers"][0]["slack_user_id"] = json!("WOTHER");
    fixture.save();
    fixture.rejected();
    let scopes: Vec<_> = (0..513)
        .map(|index| {
            let mut entry = scope.clone();
            entry["channel_id"] = json!(uuid::Uuid::from_u128(100 + index));
            entry["slack_channel_id"] = json!(format!("C{index}"));
            entry
        })
        .collect();
    fixture.document["scopes"] = json!(&scopes[..512]);
    fixture.save();
    fixture.accepted();
    fixture.document["scopes"] = json!(scopes);
    fixture.save();
    fixture.rejected();
}

#[test]
fn directory_targets_require_separate_version_and_never_accept_inline_viewers() {
    let mut fixture = Fixture::new();
    fixture.document["version"] = json!(2);
    fixture.document.as_object_mut().unwrap().remove("scopes");
    let scope = json!({
        "workspace_id": uuid::Uuid::from_u128(1),
        "team_id": "TTEST",
        "channel_id": uuid::Uuid::from_u128(2),
        "channel_slack_id": "CTEST"
    });
    fixture.document["directory_scopes"] = json!([scope.clone()]);
    fixture.document["method_minimum_intervals_ms"] =
        json!([250, 1500, 1500, 750, 1500, 1500, 1500, 750]);
    fixture.save();
    fixture.accepted();
    let original = fixture.document.clone();
    for (key, value) in [
        ("version", json!(1)),
        ("scopes", json!([])),
        ("directory_scopes", json!([])),
        ("directory_scopes", json!([scope.clone(), scope])),
        ("method_minimum_intervals_ms", Value::Null),
        (
            "slack_method_intervals_ms",
            json!([250, 1500, 1500, 750, 1500, 1500, 1500, 750]),
        ),
    ] {
        fixture.document = original.clone();
        fixture.document[key] = value;
        fixture.save();
        fixture.rejected();
    }
    fixture.document = original.clone();
    fixture
        .document
        .as_object_mut()
        .unwrap()
        .remove("method_minimum_intervals_ms");
    fixture.save();
    fixture.rejected();
    for value in [
        json!([0, 1, 1, 1, 1, 1, 1, 1]),
        json!([1]),
        json!([1, 1, 1, 1, 1, 1, 1, 4294967295001u64]),
    ] {
        fixture.document = original.clone();
        fixture.document["method_minimum_intervals_ms"] = value;
        fixture.save();
        fixture.rejected();
    }
    fixture.document = original;
    fixture.document["directory_scopes"][0]["viewers"] = json!([]);
    fixture.save();
    fixture.rejected();
}

#[test]
fn directory_membership_accepts_512_explicit_targets_but_no_duplicate_source_or_discovery() {
    let mut fixture = Fixture::new();
    fixture.document["version"] = json!(2);
    fixture.document.as_object_mut().unwrap().remove("scopes");
    fixture.document["method_minimum_intervals_ms"] =
        json!([250, 1500, 1500, 750, 1500, 1500, 1500, 750]);
    let targets: Vec<_>=(0..513).map(|i| json!({"workspace_id":uuid::Uuid::from_u128(1),
        "team_id":"TTEST","channel_id":uuid::Uuid::from_u128(100+i),"channel_slack_id":format!("CTARGET{i}")})).collect();
    fixture.document["directory_scopes"] = json!(&targets[..512]);
    fixture.save();
    fixture.accepted();
    let original = fixture.document.clone();
    fixture.document["directory_scopes"] = json!(targets);
    fixture.save();
    fixture.rejected();
    fixture.document = original.clone();
    fixture.document["directory_scopes"][1]["channel_slack_id"] = json!("CTARGET0");
    fixture.save();
    fixture.rejected();
    fixture.document = original.clone();
    fixture.document["directory_scopes"][1]["team_id"] = json!("TOTHER");
    fixture.save();
    fixture.rejected();
    for key in ["discover", "auto_join"] {
        fixture.document = original.clone();
        fixture.document[key] = json!(true);
        fixture.save();
        fixture.rejected();
    }
}

#[test]
fn rolling_membership_bounds_and_clock_are_not_configuration_overrides_or_freshness_extensions() {
    let mut fixture = Fixture::new();
    fixture.document["version"] = json!(2);
    fixture.document.as_object_mut().unwrap().remove("scopes");
    fixture.document["method_minimum_intervals_ms"] =
        json!([250, 1500, 1500, 750, 1500, 1500, 1500, 750]);
    fixture.document["directory_scopes"]=json!((0..140).map(|index|json!({"workspace_id":uuid::Uuid::from_u128(1),
        "team_id":"TTEST","channel_id":uuid::Uuid::from_u128(100+index),"channel_slack_id":format!("CTARGET{index}")})).collect::<Vec<_>>());
    fixture.save();
    fixture.accepted();
    let original = fixture.document.clone();
    for (key, value) in [
        ("max_pending", json!(140)),
        ("max_turns", json!(140)),
        ("clock", json!("synthetic")),
        ("source_factory", json!("synthetic")),
        ("freshness_seconds", json!(1800)),
        ("lease_seconds", json!(600)),
    ] {
        fixture.document = original.clone();
        fixture.document[key] = value;
        fixture.save();
        fixture.rejected();
    }
    fixture.document = original;
    fixture.document["acquisition_timeout_seconds"] = json!(301);
    fixture.save();
    fixture.rejected();
}

#[test]
fn nested_scope_and_identity_contracts_are_strict() {
    let mut fixture = Fixture::new();
    let original = fixture.document.clone();
    for (pointer, value) in [
        ("/scopes/0/workspace_id", json!(uuid::Uuid::nil())),
        ("/scopes/0/channel_id", json!(uuid::Uuid::nil())),
        ("/scopes/0/slack_team_id", json!("*")),
        ("/scopes/0/slack_channel_id", json!("GPRIVATE")),
        ("/scopes/0/viewers", json!([])),
        ("/scopes/0/viewers/0/principal_id", json!(uuid::Uuid::nil())),
        (
            "/scopes/0/viewers/0/identity_link_id",
            json!(uuid::Uuid::nil()),
        ),
        ("/scopes/0/viewers/0/slack_user_id", json!("utest")),
        ("/scopes/0/viewers/0/slack_user_id", json!("U*")),
        (
            "/scopes/0/viewers/0/slack_user_id",
            json!(format!("U{}", "A".repeat(64))),
        ),
    ] {
        fixture.document = original.clone();
        *fixture.document.pointer_mut(pointer).unwrap() = value;
        fixture.save();
        fixture.rejected();
    }
    for pointer in ["/scopes/0", "/scopes/0/viewers/0"] {
        fixture.document = original.clone();
        fixture.document.pointer_mut(pointer).unwrap()["extra"] = json!(true);
        fixture.save();
        fixture.rejected();
    }
    fixture.document = original;
    fixture.document["scopes"][0]["viewers"][0]["slack_user_id"] = json!("WTEST");
    fixture.save();
    fixture.accepted();
    let encoded = serde_json::to_string(&fixture.document).unwrap().replace(
        "\"slack_user_id\":\"WTEST\"",
        "\"slack_user_id\":\"WTEST\",\"slack_user_id\":\"WTEST\"",
    );
    private_write(&fixture.config, encoded.as_bytes());
    fixture.rejected();
}

#[test]
fn tokens_are_one_bounded_ascii_line_and_never_echoed() {
    let fixture = Fixture::new();
    for bytes in [
        b"".as_slice(),
        b"\n",
        b"fake\r\n",
        b"fake\n\n",
        b"fake\0",
        b"fake\t",
        b"fake\x7f",
        b"fake\xff",
        b"fake token",
        b" fake",
    ] {
        private_write(&fixture.token, bytes);
        fixture.rejected();
    }
    private_write(&fixture.token, &vec![b'x'; 4096]);
    fixture.accepted();
    private_write(&fixture.token, format!("{}\n", "x".repeat(4096)).as_bytes());
    fixture.accepted();
    private_write(&fixture.token, &vec![b'x'; 4097]);
    fixture.rejected();
    private_write(&fixture.token, &vec![b'x'; 4098]);
    fixture.rejected();
}

#[test]
fn files_require_private_regular_single_link_symlink_free_absolute_paths() {
    let mut fixture = Fixture::new();
    for path in [&fixture.config, &fixture.database, &fixture.token] {
        let saved = fs::read(path).unwrap();
        for mode in [0o644, 0o400, 0o660, 0o1600] {
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
            fixture.rejected();
        }
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
        let hard = fixture.root.join("hardlink");
        fs::hard_link(path, &hard).unwrap();
        fixture.rejected();
        fs::remove_file(hard).unwrap();
        let original = fixture.root.join("original");
        fs::rename(path, &original).unwrap();
        symlink(&original, path).unwrap();
        fixture.rejected();
        fs::remove_file(path).unwrap();
        fs::create_dir(path).unwrap();
        fixture.rejected();
        fs::remove_dir(path).unwrap();
        fs::rename(original, path).unwrap();
        private_write(path, &vec![b'x'; 1024 * 1024 + 1]);
        fixture.rejected();
        private_write(path, &saved);
    }
    for key in ["database_url_file", "slack_token_file"] {
        let original = fixture.document[key].clone();
        fixture.document[key] = json!("relative-synthetic-file");
        fixture.save();
        fixture.rejected();
        fixture.document[key] = original;
    }
    let alias = fixture.root.join("alias");
    symlink(&fixture.root, &alias).unwrap();
    fixture.document["slack_token_file"] = json!(alias.join("token.txt"));
    fixture.save();
    fixture.rejected();
    fixture.document["slack_token_file"] = json!(format!("{}/./token.txt", fixture.root.display()));
    fixture.save();
    fixture.rejected();
    assert_rejected(
        Command::new(env!("CARGO_BIN_EXE_slacklogger-membership"))
            .env_clear()
            .current_dir(&fixture.root)
            .args(["--config", "settings.json", "check"])
            .output()
            .unwrap(),
    );
}

#[test]
fn remote_database_and_ambient_credentials_cannot_bypass_explicit_files() {
    let fixture = Fixture::new();
    let saved = fs::read(&fixture.database).unwrap();
    for database in [
        "postgres://synthetic:pw@localhost:5432/synthetic",
        "postgres://synthetic:pw@192.0.2.1:5432/synthetic",
        "postgres://synthetic@127.0.0.1:5432/synthetic",
        "postgres://synthetic:pw@127.0.0.1:5432/synthetic?passfile=/synthetic",
        "postgres:///synthetic?service=synthetic",
    ] {
        private_write(&fixture.database, database.as_bytes());
        fixture.rejected();
    }
    private_write(&fixture.database, &saved);
    for variable in [
        "PGHOST",
        "PGPASSWORD",
        "PGPASSFILE",
        "PGSERVICE",
        "PGOPTIONS",
        "PGUNKNOWN",
    ] {
        let output = fixture
            .command()
            .env(variable, "synthetic-sensitive-value")
            .arg("check")
            .output()
            .unwrap();
        assert_eq!(output.stderr, b"membership_environment_invalid\n");
        assert_rejected(output);
    }
    for (path, name) in [
        (&fixture.database, "DATABASE_URL"),
        (&fixture.token, "SLACK_TOKEN"),
    ] {
        let saved = fs::read(path).unwrap();
        fs::remove_file(path).unwrap();
        assert_rejected(
            fixture
                .command()
                .env(name, "synthetic-sensitive-value")
                .arg("check")
                .output()
                .unwrap(),
        );
        private_write(path, &saved);
    }
}

#[test]
fn cli_requires_an_explicit_command_and_never_echoes_supplied_arguments() {
    let fixture = Fixture::new();
    assert_rejected(fixture.command().output().unwrap());
    for args in [
        vec!["check"],
        vec!["once"],
        vec!["run"],
        vec!["--token", "synthetic-sensitive-value"],
        vec!["synthetic-sensitive-value"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_slacklogger-membership"))
            .env_clear()
            .args(args)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2));
        assert_eq!(output.stderr, b"membership_arguments_invalid\n");
        assert_rejected(output);
    }
    for command in [
        "configure",
        "disable",
        "migrate",
        "seed",
        "serve",
        "synthetic-sensitive-value",
    ] {
        assert_rejected(fixture.command().arg(command).output().unwrap());
    }
    for flag in ["--help", "--version"] {
        let output = Command::new(env!("CARGO_BIN_EXE_slacklogger-membership"))
            .env_clear()
            .arg(flag)
            .output()
            .unwrap();
        assert!(output.status.success());
        assert!(!output.stdout.is_empty());
        assert!(output.stderr.is_empty());
    }
    // Both active commands still validate locally before building any client.
    private_write(&fixture.config, b"{\"synthetic-sensitive-value\":true}");
    for command in ["once", "run"] {
        assert_rejected(fixture.command().arg(command).output().unwrap());
    }
}

// The real executable must honor both signals while PostgreSQL startup is
// stalled. This loopback listener never completes the database handshake, so
// admission cannot succeed and no Slack HTTP client/acquisition can be reached.
#[tokio::test]
async fn real_executable_cancels_database_startup_on_sigint_and_sigterm() {
    use std::{
        process::{Child, Stdio},
        time::{Duration, Instant},
    };
    struct OwnedChild(Option<Child>);
    impl Drop for OwnedChild {
        fn drop(&mut self) {
            if let Some(child) = &mut self.0 {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
    for signal in [libc::SIGINT, libc::SIGTERM] {
        let fixture = Fixture::new();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        private_write(
            &fixture.database,
            format!("postgres://synthetic_writer:fake@127.0.0.1:{port}/synthetic_db").as_bytes(),
        );
        let child = fixture
            .command()
            .arg("run")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut child = OwnedChild(Some(child));
        let (_connection, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .ok()
            .and_then(Result::ok)
            .expect("synthetic startup connection missing");
        let owned = child.0.as_mut().unwrap();
        // SAFETY: this unreaped child handle pins the process identity. Only the
        // child created above is signalled; no process-name lookup is involved.
        assert_eq!(unsafe { libc::kill(owned.id() as libc::pid_t, signal) }, 0);
        let deadline = Instant::now() + Duration::from_secs(6);
        while owned.try_wait().unwrap().is_none() {
            assert!(
                Instant::now() < deadline,
                "membership signal shutdown exceeded bound"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let output = child.0.take().unwrap().wait_with_output().unwrap();
        assert!(output.status.success(), "membership signal shutdown failed");
        assert!(
            output.stdout.is_empty() && output.stderr.is_empty(),
            "unexpected shutdown output"
        );
    }
}

mod coordination {
    use archive_core::membership::{
        CompleteMembershipSnapshot, MembershipAttempt, MembershipScope, MembershipSource,
        MembershipSyncError, MembershipSyncStore, MembershipSyncSummary, MembershipViewer,
    };
    use async_trait::async_trait;
    use chrono::Utc;
    use slacklogger::membership_runtime::synchronize_scopes;
    use std::{
        sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    struct DeferredStore {
        retry_at: chrono::DateTime<Utc>,
        calls: AtomicUsize,
    }
    #[async_trait]
    impl MembershipSyncStore for DeferredStore {
        async fn begin(
            &self,
            _: &MembershipScope,
        ) -> Result<MembershipAttempt, MembershipSyncError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Err(MembershipSyncError::Deferred {
                retry_at: self.retry_at,
            })
        }
        async fn commit(
            &self,
            _: &MembershipAttempt,
            _: &CompleteMembershipSnapshot,
        ) -> Result<MembershipSyncSummary, MembershipSyncError> {
            panic!("deferred commit")
        }
        async fn record_failure(
            &self,
            _: &MembershipAttempt,
            _: MembershipSyncError,
        ) -> Result<(), MembershipSyncError> {
            panic!("deferred failure mutation")
        }
    }
    struct NeverSource;
    #[async_trait]
    impl MembershipSource for NeverSource {
        async fn acquire(
            &self,
            _: &MembershipAttempt,
        ) -> Result<CompleteMembershipSnapshot, MembershipSyncError> {
            panic!("deferred acquisition")
        }
    }
    fn scope() -> MembershipScope {
        MembershipScope {
            workspace_id: uuid::Uuid::from_u128(1),
            slack_team_id: "TTEST".into(),
            channel_id: uuid::Uuid::from_u128(2),
            slack_channel_id: "CTEST".into(),
            viewers: vec![MembershipViewer {
                principal_id: uuid::Uuid::from_u128(3),
                identity_link_id: uuid::Uuid::from_u128(4),
                slack_user_id: "UTEST".into(),
            }],
        }
    }

    #[tokio::test]
    async fn deferred_schedule_prevents_acquisition_and_bounds_idle_polling() {
        let now = Utc::now();
        let store = DeferredStore {
            retry_at: now + chrono::Duration::seconds(19),
            calls: AtomicUsize::new(0),
        };
        let report =
            synchronize_scopes(&store, &NeverSource, &[scope()], Duration::from_secs(1)).await;
        assert_eq!(report.deferred, 1);
        assert_eq!(report.completed + report.failed + report.blocked, 0);
        assert_eq!(store.calls.load(Ordering::SeqCst), 1);
        assert_eq!(report.idle_wait(now), Duration::from_secs(19));
        assert_eq!(
            report.idle_wait(now - chrono::Duration::hours(1)),
            Duration::from_secs(30)
        );
        assert_eq!(
            report.idle_wait(now + chrono::Duration::hours(1)),
            Duration::from_secs(1)
        );
    }

    struct ErrorStore(Mutex<Vec<uuid::Uuid>>);
    #[async_trait]
    impl MembershipSyncStore for ErrorStore {
        async fn begin(
            &self,
            scope: &MembershipScope,
        ) -> Result<MembershipAttempt, MembershipSyncError> {
            self.0.lock().unwrap().push(scope.channel_id);
            if self.0.lock().unwrap().len() == 1 {
                Err(MembershipSyncError::Blocked)
            } else {
                Err(MembershipSyncError::Unavailable)
            }
        }
        async fn commit(
            &self,
            _: &MembershipAttempt,
            _: &CompleteMembershipSnapshot,
        ) -> Result<MembershipSyncSummary, MembershipSyncError> {
            panic!("rejected commit")
        }
        async fn record_failure(
            &self,
            _: &MembershipAttempt,
            _: MembershipSyncError,
        ) -> Result<(), MembershipSyncError> {
            panic!("unclaimed failure mutation")
        }
    }

    #[tokio::test]
    async fn a_blocked_scope_does_not_skip_other_explicit_scopes_or_spin_on_errors() {
        let first = scope();
        let mut second = first.clone();
        second.channel_id = uuid::Uuid::from_u128(55);
        second.slack_channel_id = "CSECOND".into();
        let store = ErrorStore(Mutex::new(Vec::new()));
        let report = synchronize_scopes(
            &store,
            &NeverSource,
            &[first.clone(), second.clone()],
            Duration::from_secs(1),
        )
        .await;
        assert_eq!(report.blocked, 1);
        assert_eq!(report.failed, 1);
        assert_eq!(
            *store.0.lock().unwrap(),
            vec![first.channel_id, second.channel_id]
        );
        assert_eq!(report.idle_wait(Utc::now()), Duration::from_secs(5));
    }

    struct SequentialStore(Arc<Mutex<Vec<&'static str>>>);
    #[async_trait]
    impl MembershipSyncStore for SequentialStore {
        async fn begin(
            &self,
            scope: &MembershipScope,
        ) -> Result<MembershipAttempt, MembershipSyncError> {
            self.0.lock().unwrap().push("begin");
            let now = Utc::now();
            Ok(MembershipAttempt {
                scope: scope.clone(),
                revision: uuid::Uuid::new_v4(),
                run_id: uuid::Uuid::new_v4(),
                fence: 1,
                observed_at: now,
                fresh_until: now + chrono::Duration::seconds(600),
                channel_private: false,
            })
        }
        async fn commit(
            &self,
            attempt: &MembershipAttempt,
            snapshot: &CompleteMembershipSnapshot,
        ) -> Result<MembershipSyncSummary, MembershipSyncError> {
            assert!(snapshot.matches_attempt(attempt));
            self.0.lock().unwrap().push("commit");
            Ok(MembershipSyncSummary {
                active: 0,
                inactive: 1,
                pages: 1,
            })
        }
        async fn record_failure(
            &self,
            _: &MembershipAttempt,
            _: MembershipSyncError,
        ) -> Result<(), MembershipSyncError> {
            panic!("cancellation must leave claim incomplete")
        }
    }

    struct SequentialSource {
        events: Arc<Mutex<Vec<&'static str>>>,
        calls: AtomicUsize,
        second_entered: tokio::sync::Notify,
    }
    struct DropFetch(Arc<Mutex<Vec<&'static str>>>);
    impl Drop for DropFetch {
        fn drop(&mut self) {
            self.0.lock().unwrap().push("drop_fetch");
        }
    }
    #[async_trait]
    impl MembershipSource for SequentialSource {
        async fn acquire(
            &self,
            attempt: &MembershipAttempt,
        ) -> Result<CompleteMembershipSnapshot, MembershipSyncError> {
            self.events.lock().unwrap().push("acquire");
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                return CompleteMembershipSnapshot::new(attempt, Default::default(), 1);
            }
            let _guard = DropFetch(self.events.clone());
            self.second_entered.notify_one();
            std::future::pending().await
        }
    }

    #[tokio::test]
    async fn scopes_are_sequential_and_cancellation_drops_only_the_incomplete_fetch() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let store = SequentialStore(events.clone());
        let source = SequentialSource {
            events: events.clone(),
            calls: AtomicUsize::new(0),
            second_entered: tokio::sync::Notify::new(),
        };
        let scopes: Vec<_> = (0..3)
            .map(|index| {
                let mut scope = scope();
                scope.channel_id = uuid::Uuid::from_u128(20 + index);
                scope.slack_channel_id = format!("C{index}");
                scope
            })
            .collect();
        {
            let cycle = synchronize_scopes(&store, &source, &scopes, Duration::from_secs(300));
            tokio::pin!(cycle);
            tokio::select! {
                _ = &mut cycle => panic!("pending scope completed"),
                _ = source.second_entered.notified() => {},
            }
        }
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                "begin",
                "acquire",
                "commit",
                "begin",
                "acquire",
                "drop_fetch"
            ]
        );
        assert_eq!(source.calls.load(Ordering::SeqCst), 2);
    }
}
