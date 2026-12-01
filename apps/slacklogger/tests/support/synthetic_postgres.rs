//! Shared admission for parent-provisioned, fresh synthetic PostgreSQL fixtures.
//! macOS retains the OpenCode-temp profile. Linux additionally requires a live
//! namespace witness and an explicitly versioned PG17/TDE profile. No provisioning,
//! cleanup, secret discovery, or fallback to a plaintext Linux database occurs here.
//!
//! Linux requires SLACKLOGGER_MODE=d0, SLACKLOGGER_AUTH_TEST_ROOT, both
//! SLACKLOGGER_AUTH_TEST_{PG_TDE,VECTOR}_VERSION values (pg_extension.extversion),
//! and SLACKLOGGER_D0_ISOLATION_{PROOF_FILE,RUN_ID,SNAPSHOT}. Root is exactly
//! /home/slackdev/slacklogger-auth-verification-<run>, with a 1..=32 character
//! ASCII alphanumeric/dash run matching RUN_ID. PGDATA/socket are its pgdata/socket
//! children; config is one 1..=64 character alphanumeric/dot/underscore/dash filename
//! beginning with an alphanumeric. Each caller retains its own synthetic opt-in.

use sqlx::PgPool;
use std::{
    ffi::CString,
    fs::{self, File, Metadata},
    io::Read,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{ffi::OsStrExt, fs::MetadataExt},
    },
    path::{Component, Path, PathBuf},
};

#[cfg(target_os = "linux")]
#[path = "d0_isolation.rs"]
mod d0_isolation;

#[track_caller]
fn checked<T, E>(result: Result<T, E>, label: &'static str) -> T {
    result.ok().expect(label)
}

pub struct Admission {
    #[cfg(target_os = "linux")]
    root: PathBuf,
    #[cfg(target_os = "linux")]
    tde_version: String,
    #[cfg(target_os = "linux")]
    vector_version: String,
}

/// Must run before reading fixture configuration or constructing DB options.
/// Linux's root suffix must equal the witness's run ID; its source SHA is checked
/// by the unchanged version-2 d0_isolation protocol, not trusted as attestation.
pub fn admit() -> Admission {
    assert!(
        !std::env::vars_os().any(|(key, _)| key.as_encoded_bytes().starts_with(b"PG")),
        "PostgreSQL environment must be absent"
    );
    #[cfg(target_os = "linux")]
    {
        assert!(
            std::env::var("SLACKLOGGER_MODE").ok().as_deref() == Some("d0"),
            "synthetic D0 mode required"
        );
        // SAFETY: UID accessors take no pointers and have no side effects.
        assert!(
            unsafe { libc::getuid() } == 1000 && unsafe { libc::geteuid() } == 1000,
            "synthetic Linux fixture requires UID 1000"
        );
        let root = PathBuf::from(
            std::env::var_os("SLACKLOGGER_AUTH_TEST_ROOT")
                .expect("explicit synthetic Linux root required"),
        );
        let run = std::env::var("SLACKLOGGER_D0_ISOLATION_RUN_ID")
            .expect("synthetic isolation run required");
        assert!(
            linux_policy::root_matches(&root, &run),
            "invalid synthetic Linux root"
        );
        private_directory(&root);
        checked(
            d0_isolation::require(),
            "synthetic namespace proof rejected",
        );
        let interfaces = checked(
            fs::read_to_string("/proc/net/dev"),
            "interface probe failed",
        );
        let ipv4 = checked(
            fs::read_to_string("/proc/net/route"),
            "IPv4 route probe failed",
        );
        let ipv6 = checked(
            fs::read_to_string("/proc/net/ipv6_route"),
            "IPv6 route probe failed",
        );
        assert!(
            linux_policy::loopback_interfaces(&interfaces)
                && linux_policy::loopback_ipv4_routes(&ipv4)
                && linux_policy::loopback_ipv6_routes(&ipv6),
            "synthetic namespace must have only loopback and no external routes"
        );
        let version = |name| {
            let value = std::env::var(name).expect("explicit extension version required");
            assert!(
                linux_policy::version(&value),
                "invalid expected extension version"
            );
            value
        };
        Admission {
            root,
            tde_version: version("SLACKLOGGER_AUTH_TEST_PG_TDE_VERSION"),
            vector_version: version("SLACKLOGGER_AUTH_TEST_VECTOR_VERSION"),
        }
    }
    #[cfg(target_os = "macos")]
    {
        Admission {}
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    panic!("synthetic fixture platform unsupported");
}

fn canonical(path: &Path) {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::RootDir | Component::Normal(_) => normalized.push(component.as_os_str()),
            _ => panic!("fixture path must be absolute and normalized"),
        }
    }
    assert!(
        path.is_absolute() && path != Path::new("/") && normalized.as_os_str() == path.as_os_str(),
        "fixture path must be absolute and normalized"
    );
    assert!(
        checked(path.canonicalize(), "fixture path unavailable").as_os_str() == path.as_os_str(),
        "fixture path must be canonical"
    );
}

/// Walk every component with O_NOFOLLOW, including ancestors. The canonical
/// check alone would not prevent a later ancestor replacement with a symlink.
fn open_path(path: &Path, directory: bool) -> File {
    canonical(path);
    let mut current = checked(File::open("/"), "fixture path unavailable");
    let components: Vec<_> = path.components().skip(1).collect();
    for (index, component) in components.iter().enumerate() {
        let name = checked(
            CString::new(component.as_os_str().as_bytes()),
            "invalid fixture path component",
        );
        let flags = if directory || index + 1 < components.len() {
            libc::O_DIRECTORY
        } else {
            0
        };
        // SAFETY: current owns a live directory FD; name is NUL-terminated.
        let fd = unsafe {
            libc::openat(
                current.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC | flags,
            )
        };
        assert!(fd >= 0, "fixture path traversal rejected");
        // SAFETY: openat returned a fresh owned FD.
        current = unsafe { File::from_raw_fd(fd) };
    }
    current
}

fn private_directory(path: &Path) {
    let metadata = checked(
        open_path(path, true).metadata(),
        "fixture directory unavailable",
    );
    // SAFETY: geteuid has no pointer arguments or side effects.
    let uid = unsafe { libc::geteuid() };
    assert!(
        metadata.is_dir() && metadata.uid() == uid && metadata.mode() & 0o7777 == 0o700,
        "unsafe fixture directory"
    );
}

fn private_file(metadata: &Metadata) -> bool {
    // SAFETY: geteuid has no pointer arguments or side effects.
    let uid = unsafe { libc::geteuid() };
    metadata.is_file()
        && metadata.uid() == uid
        && metadata.mode() & 0o7777 == 0o600
        && metadata.nlink() == 1
        && metadata.len() > 0
        && metadata.len() <= 4096
}

fn unchanged(before: &Metadata, after: &Metadata) -> bool {
    before.dev() == after.dev()
        && before.ino() == after.ino()
        && before.uid() == after.uid()
        && before.gid() == after.gid()
        && before.mode() == after.mode()
        && before.nlink() == after.nlink()
        && before.len() == after.len()
        && before.mtime() == after.mtime()
        && before.mtime_nsec() == after.mtime_nsec()
        && before.ctime() == after.ctime()
        && before.ctime_nsec() == after.ctime_nsec()
}

impl Admission {
    fn approved_path(&self, path: &Path) {
        canonical(path);
        #[cfg(target_os = "linux")]
        assert!(
            path.starts_with(&self.root),
            "fixture outside approved Linux root"
        );
        #[cfg(target_os = "macos")]
        assert!(
            path.starts_with("/private/var/folders")
                && path.ancestors().any(|p| {
                    p.file_name().is_some_and(|n| n == "opencode")
                        && p.parent()
                            .and_then(Path::file_name)
                            .is_some_and(|n| n == "T")
                }),
            "fixture outside approved OpenCode temp"
        );
    }

    pub fn read_config(&self, path: &Path) -> Vec<u8> {
        self.approved_path(path);
        #[cfg(target_os = "linux")]
        assert!(
            linux_policy::config_path(&self.root, path),
            "fixture config must be a bounded filename directly under approved root"
        );
        let before = checked(fs::symlink_metadata(path), "fixture config unavailable");
        assert!(private_file(&before), "unsafe fixture config metadata");
        let file = open_path(path, false);
        let opened = checked(file.metadata(), "fixture config unavailable");
        assert!(
            private_file(&opened) && unchanged(&before, &opened),
            "fixture config changed before read"
        );
        let mut bytes = Vec::new();
        checked(
            (&file).take(4097).read_to_end(&mut bytes),
            "fixture config read failed",
        );
        let after = checked(file.metadata(), "fixture config unavailable");
        let rebound = checked(
            open_path(path, false).metadata(),
            "fixture config unavailable",
        );
        assert!(
            private_file(&after)
                && unchanged(&opened, &after)
                && unchanged(&after, &rebound)
                && bytes.len() as u64 == after.len(),
            "fixture config changed during read"
        );
        bytes
    }

    /// Also usable for membership's existing private config-parent requirement.
    pub fn directory(&self, path: &Path) {
        self.approved_path(path);
        private_directory(path);
    }

    pub fn directories(&self, socket: &Path, data: &Path) {
        #[cfg(target_os = "linux")]
        {
            private_directory(&self.root);
            assert!(
                socket.as_os_str() == self.root.join("socket").as_os_str()
                    && data.as_os_str() == self.root.join("pgdata").as_os_str(),
                "fixture directory layout mismatch"
            );
        }
        self.directory(socket);
        self.directory(data);
    }

    pub async fn identity(&self, pool: &PgPool, database: &str, user: &str) {
        let actual: (String, String, String, bool) = checked(
            sqlx::query_as(
                "SELECT current_database(), current_user::text, session_user::text, \
                 inet_server_addr() IS NULL",
            )
            .fetch_one(pool)
            .await,
            "fixture identity probe failed",
        );
        assert!(
            actual.0 == database && actual.1 == user && actual.2 == user && actual.3,
            "fixture connection identity mismatch"
        );
    }

    pub async fn before_migrations(&self, owner: &PgPool, data: &Path) {
        let actual_data: String = checked(
            sqlx::query_scalar("SHOW data_directory")
                .fetch_one(owner)
                .await,
            "fixture data directory probe failed",
        );
        let listen: String = checked(
            sqlx::query_scalar("SHOW listen_addresses")
                .fetch_one(owner)
                .await,
            "fixture listener probe failed",
        );
        assert!(
            Path::new(&actual_data).as_os_str() == data.as_os_str() && listen.is_empty(),
            "fixture must match PGDATA and have no TCP listener"
        );
        let schema: bool = checked(
            sqlx::query_scalar("SELECT current_schema() = 'public'")
                .fetch_one(owner)
                .await,
            "fixture schema probe failed",
        );
        assert!(schema, "fixture migration schema must be public");
        // No extension exceptions without a reviewed, explicitly named inventory.
        // In particular, never accept a previous migrated fixture, even if empty.
        let count: i64 = checked(
            sqlx::query_scalar(
                "SELECT count(*) FROM pg_catalog.pg_class c \
                 JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace \
                 WHERE n.nspname='public' AND c.relkind IN ('r','p','f','m','v','S')",
            )
            .fetch_one(owner)
            .await,
            "fixture freshness probe failed",
        );
        assert!(count == 0, "fixture database is not fresh");
        #[cfg(target_os = "linux")]
        self.tde_profile(owner).await;
    }

    pub async fn after_migrations(&self, owner: &PgPool, owner_user: &str) {
        #[cfg(target_os = "linux")]
        {
            self.tde_profile(owner).await;
            let encrypted: bool = checked(
                sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_class c \
                         JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace \
                         WHERE n.nspname='public' AND c.relkind='r') \
                     AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_class c \
                         JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace \
                         LEFT JOIN pg_catalog.pg_am a ON a.oid=c.relam \
                         JOIN pg_catalog.pg_roles r ON r.oid=c.relowner \
                         WHERE n.nspname='public' AND c.relkind IN ('r','p') \
                         AND (a.amname IS DISTINCT FROM 'tde_heap' OR r.rolname <> $1)) \
                     AND NOT EXISTS (SELECT 1 FROM (VALUES ('sessions'), \
                         ('browser_login_policies'), ('memberships'), \
                          ('membership_sync_state'), ('messages'), \
                          ('workspace_directory_targets'), ('slack_method_budget'), \
                          ('public_collection_target_admissions'), \
                          ('public_collector_schedule')) required(name) \
                         WHERE pg_catalog.to_regclass('public.' || required.name) IS NULL)",
                )
                .bind(owner_user)
                .fetch_one(owner)
                .await,
                "fixture encrypted table inventory probe failed",
            );
            assert!(
                encrypted,
                "all application tables must be migration-owned tde_heap"
            );
            self.inspect_relations(owner).await;
        }
        #[cfg(not(target_os = "linux"))]
        let _ = (owner, owner_user);
    }

    #[cfg(target_os = "linux")]
    async fn tde_profile(&self, owner: &PgPool) {
        let valid: bool = checked(
            sqlx::query_scalar(
                "SELECT current_setting('server_version_num')::int BETWEEN 170000 AND 179999 \
                 AND current_setting('default_table_access_method') = 'tde_heap' \
                 AND current_setting('pg_tde.enforce_encryption', true) IS NOT DISTINCT FROM 'on' \
                 AND current_setting('pg_tde.wal_encrypt', true) IS NOT DISTINCT FROM 'on' \
                 AND EXISTS (SELECT 1 FROM pg_catalog.pg_extension \
                     WHERE extname='pg_tde' AND extversion=$1) \
                 AND EXISTS (SELECT 1 FROM pg_catalog.pg_extension \
                     WHERE extname='vector' AND extversion=$2)",
            )
            .bind(&self.tde_version)
            .bind(&self.vector_version)
            .fetch_one(owner)
            .await,
            "fixture TDE profile probe failed",
        );
        assert!(
            valid,
            "fixture requires exact extension versions and encrypted PG17 profile"
        );
    }

    #[cfg(target_os = "linux")]
    async fn inspect_relations(&self, owner: &PgPool) {
        // crypto-lab.md records pg_tde_is_encrypted for heap/index/TOAST. Resolve
        // only the pinned extension's actual regclass -> boolean function; a
        // same-named user function or unsupported signature is not a fallback.
        let schemas: Vec<String> = checked(
            sqlx::query_scalar(
                "SELECT n.nspname::text FROM pg_catalog.pg_proc p \
                 JOIN pg_catalog.pg_namespace n ON n.oid=p.pronamespace \
                 JOIN pg_catalog.pg_depend d ON d.classid='pg_catalog.pg_proc'::regclass \
                     AND d.objid=p.oid AND d.objsubid=0 AND d.deptype='e' \
                     AND d.refclassid='pg_catalog.pg_extension'::regclass \
                 JOIN pg_catalog.pg_extension e ON e.oid=d.refobjid \
                 WHERE e.extname='pg_tde' AND p.proname='pg_tde_is_encrypted' \
                     AND p.prokind='f' AND p.pronargs=1 AND p.pronargdefaults=0 \
                     AND p.provariadic=0 AND NOT p.proretset \
                     AND p.proargtypes[0]='pg_catalog.regclass'::regtype \
                     AND p.prorettype='pg_catalog.bool'::regtype",
            )
            .fetch_all(owner)
            .await,
            "fixture TDE inspection API probe failed",
        );
        assert!(
            schemas.len() == 1,
            "pinned pg_tde regclass inspection API required"
        );
        // Catalog-derived identifier is quoted, never interpolated as raw SQL.
        let inspection = format!(
            "SELECT \"{}\".pg_tde_is_encrypted($1::text::pg_catalog.regclass)",
            schemas[0].replace('"', "\"\"")
        );
        let relations: Vec<String> = checked(
            sqlx::query_scalar(
                "WITH tables AS (SELECT c.oid, c.reltoastrelid FROM pg_catalog.pg_class c \
                     JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace \
                     WHERE n.nspname='public' AND c.relkind='r'), \
                 heaps AS (SELECT oid FROM tables UNION SELECT reltoastrelid FROM tables \
                     WHERE reltoastrelid <> 0), \
                 relations AS (SELECT oid FROM heaps UNION SELECT i.indexrelid \
                     FROM pg_catalog.pg_index i JOIN heaps h ON h.oid=i.indrelid) \
                 SELECT pg_catalog.quote_ident(n.nspname) || '.' || pg_catalog.quote_ident(c.relname) \
                 FROM relations r JOIN pg_catalog.pg_class c ON c.oid=r.oid \
                 JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace ORDER BY c.oid",
            )
            .fetch_all(owner)
            .await,
            "fixture TDE relation inventory failed",
        );
        assert!(!relations.is_empty(), "fixture encrypted relations missing");
        for relation in relations {
            let encrypted: Option<bool> = checked(
                sqlx::query_scalar(&inspection)
                    .bind(relation)
                    .fetch_one(owner)
                    .await,
                "fixture TDE relation inspection failed",
            );
            assert!(encrypted == Some(true), "fixture relation is not encrypted");
        }
    }
}

#[cfg(any(target_os = "linux", test))]
mod linux_policy {
    use std::path::Path;

    pub(super) fn root_matches(root: &Path, run: &str) -> bool {
        (1..=32).contains(&run.len())
            && run.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            && root.as_os_str()
                == Path::new("/home/slackdev")
                    .join(format!("slacklogger-auth-verification-{run}"))
                    .as_os_str()
    }

    pub(super) fn config_path(root: &Path, path: &Path) -> bool {
        path.parent() == Some(root)
            && path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|name| {
                    (1..=64).contains(&name.len())
                        && name.as_bytes()[0].is_ascii_alphanumeric()
                        && name
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                        && path.as_os_str() == root.join(name).as_os_str()
                })
    }

    pub(super) fn version(value: &str) -> bool {
        (1..=64).contains(&value.len())
            && value.as_bytes()[0].is_ascii_digit()
            && value
                .as_bytes()
                .last()
                .is_some_and(u8::is_ascii_alphanumeric)
            && value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b))
            && !value.contains("..")
    }

    pub(super) fn loopback_interfaces(raw: &str) -> bool {
        let mut lines = raw.lines();
        if !lines.next().is_some_and(|line| line.starts_with("Inter-|"))
            || !lines
                .next()
                .is_some_and(|line| line.trim_start().starts_with("face |"))
        {
            return false;
        }
        let Some(line) = lines.next() else {
            return false;
        };
        let Some((name, counts)) = line.split_once(':') else {
            return false;
        };
        let counts: Vec<_> = counts.split_whitespace().collect();
        name.trim() == "lo"
            && counts.len() == 16
            && counts.iter().all(|n| n.parse::<u64>().is_ok())
            && lines.next().is_none()
    }

    pub(super) fn loopback_ipv4_routes(raw: &str) -> bool {
        let mut lines = raw.lines();
        if !lines.next().is_some_and(|line| {
            line.split_whitespace().collect::<Vec<_>>()
                == [
                    "Iface",
                    "Destination",
                    "Gateway",
                    "Flags",
                    "RefCnt",
                    "Use",
                    "Metric",
                    "Mask",
                    "MTU",
                    "Window",
                    "IRTT",
                ]
        }) {
            return false;
        }
        lines.all(|line| {
            let fields: Vec<_> = line.split_whitespace().collect();
            fields.len() == 11
                && fields[0] == "lo"
                && [1, 2, 3, 7]
                    .iter()
                    .all(|&i| u32::from_str_radix(fields[i], 16).is_ok())
                && [4, 5, 6, 8, 9, 10]
                    .iter()
                    .all(|&i| fields[i].parse::<u64>().is_ok())
        })
    }

    pub(super) fn loopback_ipv6_routes(raw: &str) -> bool {
        raw.lines().all(|line| {
            let fields: Vec<_> = line.split_whitespace().collect();
            fields.len() == 10
                && fields[9] == "lo"
                && [0, 2, 4].iter().all(|&i| {
                    fields[i].len() == 32 && fields[i].bytes().all(|b| b.is_ascii_hexdigit())
                })
                && [1, 3]
                    .iter()
                    .all(|&i| u8::from_str_radix(fields[i], 16).is_ok_and(|prefix| prefix <= 128))
                && [5, 6, 7, 8]
                    .iter()
                    .all(|&i| u32::from_str_radix(fields[i], 16).is_ok())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::linux_policy::*;
    use std::path::Path;

    #[test]
    fn root_is_exact_and_bound_to_run() {
        assert!(root_matches(
            Path::new("/home/slackdev/slacklogger-auth-verification-r1"),
            "r1"
        ));
        for path in [
            "/tmp/slacklogger-auth-verification-r1",
            "/home/slackdev/slacklogger-auth-verification-r2",
            "/home/slackdev/slacklogger-auth-verification-r1/child",
            "/home/slackdev/../slackdev/slacklogger-auth-verification-r1",
            "/home//slackdev/slacklogger-auth-verification-r1",
        ] {
            assert!(!root_matches(Path::new(path), "r1"));
        }
        for run in [
            "",
            "../r1",
            "r_1",
            "r 1",
            "abcdefghijklmnopqrstuvwxyz1234567",
        ] {
            assert!(!root_matches(
                &Path::new("/home/slackdev").join(format!("slacklogger-auth-verification-{run}")),
                run
            ));
        }
    }

    #[test]
    fn config_is_a_bounded_direct_child() {
        let root = Path::new("/home/slackdev/slacklogger-auth-verification-r1");
        assert!(config_path(root, &root.join("browser-r1.json")));
        for suffix in [
            "",
            ".",
            "..",
            ".hidden",
            "sub/config.json",
            "../config.json",
            "bad name.json",
        ] {
            assert!(!config_path(root, &root.join(suffix)));
        }
        assert!(!config_path(root, &root.join("x".repeat(65))));
    }

    #[test]
    fn versions_are_explicit_bounded_identifiers() {
        for value in ["2.2", "0.8.1", "2.2.2-test+1"] {
            assert!(version(value));
        }
        for value in ["", "latest", "2.2 ", "2.2\n", "2/2", "2'2", "2..2", "2."] {
            assert!(!version(value));
        }
        assert!(!version(&"2".repeat(65)));
    }

    #[test]
    fn only_one_loopback_interface_is_accepted() {
        let header = "Inter-| Receive | Transmit\n face |bytes packets errs drop fifo frame compressed multicast|bytes packets errs drop fifo colls carrier compressed\n";
        let lo = "lo: 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0\n";
        assert!(loopback_interfaces(&format!("{header}{lo}")));
        for raw in [
            String::new(),
            header.into(),
            format!("{header}lo: 0\n"),
            format!("{header}{lo}{lo}"),
            format!("{header}{}", lo.replace("lo:", "eth0:")),
        ] {
            assert!(!loopback_interfaces(&raw));
        }
    }

    #[test]
    fn route_parsers_reject_external_and_malformed_records() {
        let header = "Iface Destination Gateway Flags RefCnt Use Metric Mask MTU Window IRTT\n";
        let lo = "lo 0000007F 00000000 0001 0 0 0 000000FF 0 0 0\n";
        assert!(loopback_ipv4_routes(header));
        assert!(loopback_ipv4_routes(&format!("{header}{lo}")));
        assert!(!loopback_ipv4_routes(""));
        assert!(!loopback_ipv4_routes(&format!(
            "{header}{}",
            lo.replace("lo ", "eth0 ")
        )));
        assert!(!loopback_ipv4_routes(&format!("{header}lo malformed\n")));
        let v6 = "00000000000000000000000000000001 80 00000000000000000000000000000000 00 00000000000000000000000000000000 00000000 00000000 00000000 00000001 lo\n";
        assert!(loopback_ipv6_routes(""));
        assert!(loopback_ipv6_routes(v6));
        assert!(!loopback_ipv6_routes(&v6.replace("lo", "eth0")));
        assert!(!loopback_ipv6_routes(&v6.replace(" 80 ", " 81 ")));
        assert!(!loopback_ipv6_routes("malformed lo\n"));
    }
}
