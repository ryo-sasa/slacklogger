//! Local synthetic configuration checks; the binary must not connect in check mode.
#![cfg(unix)]

use serde_json::{Value, json};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, Output},
};

struct Fixture {
    root: PathBuf,
    config: PathBuf,
    token: PathBuf,
    document: Value,
}

fn write(path: &Path, bytes: &[u8]) {
    OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .unwrap()
        .write_all(bytes)
        .unwrap();
}

impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("directory-d0-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let root = root.canonicalize().unwrap();
        let database = root.join("database");
        let token = root.join("token");
        let config = root.join("settings.json");
        write(
            &database,
            b"postgres://synthetic:fake@127.0.0.1:1/synthetic_db\n",
        );
        write(&token, b"synthetic-no-real-token\n");
        let document = json!({
            "version": 1, "database_url_file": database, "slack_token_file": token,
            "scope": { "workspace_id": uuid::Uuid::from_u128(1), "team_id": "TTEST",
                "channel_id": uuid::Uuid::from_u128(2), "channel_slack_id": "CTEST" }
        });
        let fixture = Self {
            root,
            config,
            token,
            document,
        };
        fixture.save();
        fixture
    }
    fn save(&self) {
        write(&self.config, &serde_json::to_vec(&self.document).unwrap());
    }
    fn command(&self) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_slacklogger-directory"));
        c.env_clear().arg("--config").arg(&self.config);
        c
    }
    fn accepted(&self) {
        let r = self.command().arg("check").output().unwrap();
        assert!(r.status.success());
        assert_eq!(r.stdout, b"directory_check_ok\n");
        assert!(r.stderr.is_empty());
    }
    fn rejected(&self) {
        rejected(self.command().arg("check").output().unwrap());
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn rejected(r: Output) {
    assert!(!r.status.success());
    assert!(r.stdout.is_empty());
    assert!(matches!(
        r.stderr.as_slice(),
        b"directory_configuration_invalid\n"
            | b"directory_file_invalid\n"
            | b"directory_environment_invalid\n"
            | b"directory_arguments_invalid\n"
    ));
}

#[test]
fn offline_check_accepts_explicit_scope_without_connecting() {
    let f = Fixture::new();
    f.accepted();
    for arg in ["", "serve", "migrate", "--token=synthetic-sensitive-token"] {
        let mut c = f.command();
        if !arg.is_empty() {
            c.arg(arg);
        }
        rejected(c.output().unwrap());
    }
}

#[test]
fn schema_and_schedule_cannot_silently_broaden_or_stale_the_scope() {
    let mut f = Fixture::new();
    let original = f.document.clone();
    for (key, value) in [
        ("version", json!(2)),
        ("scope", Value::Null),
        ("scopes", json!([])),
        ("interval_seconds", json!(0)),
        ("interval_seconds", json!(86401)),
        ("freshness_seconds", json!(299)),
        ("freshness_seconds", json!(604801)),
        ("freshness_seconds", json!(300)),
        ("fake_provider", json!(true)),
        (
            "method_minimum_intervals_ms",
            json!([250, 1500, 1500, 750, 1500, 1500, 1500, 750]),
        ),
        ("method_minimum_intervals_ms", Value::Null),
    ] {
        f.document = original.clone();
        f.document[key] = value;
        f.save();
        f.rejected();
    }
    for (key, value) in [
        ("workspace_id", json!(uuid::Uuid::nil())),
        ("channel_id", json!(uuid::Uuid::nil())),
        ("team_id", json!("*")),
        ("channel_slack_id", json!("GPRIVATE")),
        ("viewers", json!([])),
    ] {
        f.document = original.clone();
        f.document["scope"][key] = value;
        f.save();
        f.rejected();
    }
    for key in ["version", "database_url_file", "slack_token_file", "scope"] {
        f.document = original.clone();
        f.document.as_object_mut().unwrap().remove(key);
        f.save();
        f.rejected();
    }
    let text = serde_json::to_string(&original).unwrap();
    write(
        &f.config,
        format!("{},\"version\":1}}", &text[..text.len() - 1]).as_bytes(),
    );
    f.rejected();
}

#[test]
fn credentials_stay_private_explicit_and_never_echoed() {
    let f = Fixture::new();
    for bytes in [
        b"".as_slice(),
        b"fake\r\n",
        b"synthetic token",
        b"synthetic\0",
        b"fake\n\n",
    ] {
        write(&f.token, bytes);
        f.rejected();
    }
    write(&f.token, b"synthetic-token");
    fs::set_permissions(&f.token, fs::Permissions::from_mode(0o644)).unwrap();
    f.rejected();
    fs::set_permissions(&f.token, fs::Permissions::from_mode(0o600)).unwrap();
    rejected(
        f.command()
            .env("PGPASSWORD", "synthetic-sensitive")
            .arg("check")
            .output()
            .unwrap(),
    );
    f.accepted();
}

#[test]
fn workspace_v2_requires_an_explicit_frozen_matching_target_set() {
    let mut f = Fixture::new();
    let target = f.document["scope"].clone();
    f.document["version"] = json!(2);
    f.document["scope"] = json!({"workspace_id": uuid::Uuid::from_u128(1), "team_id":"TTEST"});
    f.document["targets"] = json!([target.clone()]);
    f.document["method_minimum_intervals_ms"] =
        json!([250, 1500, 1500, 750, 1500, 1500, 1500, 750]);
    f.document["interval_seconds"] = json!(21600);
    f.document["freshness_seconds"] = json!(345600);
    f.save();
    f.accepted();
    let original = f.document.clone();
    for (key, value) in [
        ("version", json!(1)),
        ("targets", Value::Null),
        ("targets", json!([target.clone(), target.clone()])),
        ("workspace_name", json!("client-cannot-name-workspace")),
        ("discover", json!(true)),
        ("auto_join", json!(true)),
        ("method_minimum_intervals_ms", Value::Null),
        (
            "slack_method_intervals_ms",
            json!([250, 1500, 1500, 750, 1500, 1500, 1500, 750]),
        ),
    ] {
        f.document = original.clone();
        f.document[key] = value;
        f.save();
        f.rejected();
    }
    f.document = original.clone();
    f.document
        .as_object_mut()
        .unwrap()
        .remove("method_minimum_intervals_ms");
    f.save();
    f.rejected();
    for (key, value) in [
        ("workspace_id", json!(uuid::Uuid::from_u128(9))),
        ("team_id", json!("TOTHER")),
        ("workspace_name", json!("client-name")),
    ] {
        f.document = original.clone();
        f.document["targets"][0][key] = value;
        f.save();
        f.rejected();
    }
    let targets: Vec<_> = (0..513)
        .map(|index| {
            let mut t = target.clone();
            t["channel_id"] = json!(uuid::Uuid::from_u128(100 + index));
            t["channel_slack_id"] = json!(format!("CTARGET{index}"));
            t
        })
        .collect();
    f.document = original;
    f.document["targets"] = json!(&targets[..512]);
    f.save();
    f.accepted();
    f.document["targets"] = json!(targets);
    f.save();
    f.rejected();
    f.document["targets"] = json!([]);
    f.save();
    f.accepted();
    for value in [
        json!([0, 1500, 1500, 750, 1500, 1500, 1500, 750]),
        json!([1]),
        json!([1, 1, 1, 1, 1, 1, 1, 4294967295001u64]),
    ] {
        f.document["method_minimum_intervals_ms"] = value;
        f.save();
        f.rejected();
    }
}

#[test]
fn directory_limits_accept_seven_days_and_one_day_interval() {
    let mut f = Fixture::new();
    // Legacy (v1) mode keeps only the range checks.
    for (interval, freshness) in [(60, 300), (86400, 172800), (300, 604800)] {
        f.document["interval_seconds"] = json!(interval);
        f.document["freshness_seconds"] = json!(freshness);
        f.save();
        f.accepted();
    }
    for (interval, freshness) in [(86401, 604800), (300, 604801), (86400, 172799)] {
        f.document["interval_seconds"] = json!(interval);
        f.document["freshness_seconds"] = json!(freshness);
        f.save();
        f.rejected();
    }
}

#[test]
fn workspace_v2_freshness_must_cover_membership_freshness_interval_and_delay() {
    let mut f = Fixture::new();
    let target = f.document["scope"].clone();
    f.document["version"] = json!(2);
    f.document["scope"] = json!({"workspace_id": uuid::Uuid::from_u128(1), "team_id":"TTEST"});
    f.document["targets"] = json!([target]);
    f.document["method_minimum_intervals_ms"] =
        json!([250, 1500, 1500, 750, 1500, 1500, 1500, 750]);
    // Required: freshness >= 259200 (membership) + interval + 43200 (delay).
    for (interval, freshness, ok) in [
        (21600, 345600, true),
        (21600, 324000, true), // exactly 259200 + 21600 + 43200
        (21600, 323999, false),
        (86400, 388800, true), // exactly 259200 + 86400 + 43200
        (86400, 388799, false),
        (300, 900, false), // the former defaults no longer satisfy v2
        (21600, 259200, false),
    ] {
        f.document["interval_seconds"] = json!(interval);
        f.document["freshness_seconds"] = json!(freshness);
        f.save();
        if ok {
            f.accepted();
        } else {
            f.rejected();
        }
    }
    f.document["interval_seconds"] = json!(21600);
    f.document["freshness_seconds"] = json!(604800);
    f.save();
    f.accepted();
}
