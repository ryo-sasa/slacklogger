//! Bounded, descriptor-validated server credentials. No default path is read.
use crate::AuthError;
use serde::Deserialize;
use std::{fmt, fs::OpenOptions, io::Read, path::Path};
use zeroize::{Zeroize, Zeroizing};

const MAX_BYTES: usize = 4096;

pub struct SlackOidcCredentials {
    client_id: String,
    client_secret: Zeroizing<String>,
}

impl fmt::Debug for SlackOidcCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SlackOidcCredentials([redacted])")
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    version: u32,
    client_id: String,
    client_secret: String,
}
impl Drop for Document {
    fn drop(&mut self) {
        self.client_secret.zeroize();
    }
}

impl SlackOidcCredentials {
    /// Explicit constructor also usable with synthetic configuration.
    pub fn new(client_id: String, client_secret: String) -> Result<Self, AuthError> {
        let client_secret = Zeroizing::new(client_secret);
        if !valid_client_id(&client_id) || !valid_client_secret(&client_secret) {
            return Err(AuthError::Credentials);
        }
        Ok(Self {
            client_id,
            client_secret,
        })
    }

    pub fn load(path: impl AsRef<Path>) -> Result<Self, AuthError> {
        #[cfg(not(unix))]
        {
            let _ = path;
            Err(AuthError::Credentials)
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
            let file = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
                .open(path)
                .map_err(|_| AuthError::Credentials)?;
            let before = file.metadata().map_err(|_| AuthError::Credentials)?;
            // SAFETY: geteuid has no arguments and no memory safety preconditions.
            let euid = unsafe { libc::geteuid() };
            let valid = |m: &std::fs::Metadata| {
                m.is_file()
                    && m.nlink() == 1
                    && m.uid() == euid
                    && m.mode() & 0o7777 == 0o600
                    && m.len() > 0
                    && m.len() <= MAX_BYTES as u64
            };
            if !valid(&before) {
                return Err(AuthError::Credentials);
            }
            let mut bytes = Zeroizing::new(Vec::with_capacity(MAX_BYTES + 1));
            (&file)
                .take((MAX_BYTES + 1) as u64)
                .read_to_end(&mut bytes)
                .map_err(|_| AuthError::Credentials)?;
            let after = file.metadata().map_err(|_| AuthError::Credentials)?;
            if !valid(&after)
                || before.len() != after.len()
                || bytes.len() as u64 != after.len()
                || before.mtime() != after.mtime()
                || before.mtime_nsec() != after.mtime_nsec()
                || before.ctime() != after.ctime()
                || before.ctime_nsec() != after.ctime_nsec()
            {
                return Err(AuthError::Credentials);
            }
            Self::parse(&bytes)
        }
    }

    fn parse(bytes: &[u8]) -> Result<Self, AuthError> {
        if bytes.len() > MAX_BYTES {
            return Err(AuthError::Credentials);
        }
        let mut doc: Document =
            serde_json::from_slice(bytes).map_err(|_| AuthError::Credentials)?;
        if doc.version != 1 {
            return Err(AuthError::Credentials);
        }
        Self::new(
            std::mem::take(&mut doc.client_id),
            std::mem::take(&mut doc.client_secret),
        )
    }

    pub(crate) fn client_id(&self) -> &str {
        &self.client_id
    }
    pub(crate) fn client_secret(&self) -> &str {
        &self.client_secret
    }
}

fn valid_client_id(value: &str) -> bool {
    let Some((app, workspace)) = value.split_once('.') else {
        return false;
    };
    [app, workspace]
        .iter()
        .all(|part| (1..=32).contains(&part.len()) && part.bytes().all(|b| b.is_ascii_digit()))
}

fn valid_client_secret(value: &str) -> bool {
    let bytes = value.as_bytes();
    (16..=512).contains(&bytes.len())
        && bytes.iter().all(u8::is_ascii_graphic)
        && !(bytes[..3].eq_ignore_ascii_case(b"xox")
            && bytes[3].is_ascii_alphabetic()
            && bytes[4] == b'-')
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn strict_document_and_redaction() {
        let valid =
            br#"{"version":1,"client_id":"100000.200000","client_secret":"synthetic-secret"}"#;
        let credentials = SlackOidcCredentials::parse(valid).unwrap();
        assert_eq!(
            format!("{credentials:?}"),
            "SlackOidcCredentials([redacted])"
        );
        for invalid in [
            br#"{"version":2,"client_id":"a","client_secret":"b"}"#.as_slice(),
            br#"{"version":1,"client_id":"a","client_secret":"b","extra":true}"#.as_slice(),
            br#"{"version":1,"client_id":"a","client_secret":"b","client_secret":"c"}"#.as_slice(),
            br#"{"version":1,"client_id":"","client_secret":"b"}"#.as_slice(),
        ] {
            assert_eq!(
                SlackOidcCredentials::parse(invalid).unwrap_err(),
                AuthError::Credentials
            );
        }
        assert_eq!(
            SlackOidcCredentials::parse(&vec![b' '; 4097]).unwrap_err(),
            AuthError::Credentials
        );
        for (id, secret) in [
            ("synthetic", "synthetic-secret"),
            ("1.2", "short"),
            ("1.2", "xoxb-synthetic-token"),
            ("1.2", "secret with spaces"),
        ] {
            assert_eq!(
                SlackOidcCredentials::new(id.into(), secret.into()).unwrap_err(),
                AuthError::Credentials
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn descriptor_file_policy() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        // Only generated synthetic files; no user configuration paths.
        let root = std::env::temp_dir().join(format!(
            "archive-auth-synthetic-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        let file = root.join("credentials.json");
        std::fs::write(
            &file,
            br#"{"version":1,"client_id":"100000.200000","client_secret":"synthetic-secret"}"#,
        )
        .unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(SlackOidcCredentials::load(&file).is_ok());
        let link = root.join("symlink");
        symlink(&file, &link).unwrap();
        assert_eq!(
            SlackOidcCredentials::load(&link).unwrap_err(),
            AuthError::Credentials
        );
        let hard = root.join("hardlink");
        std::fs::hard_link(&file, &hard).unwrap();
        assert_eq!(
            SlackOidcCredentials::load(&file).unwrap_err(),
            AuthError::Credentials
        );
        std::fs::remove_file(&hard).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            SlackOidcCredentials::load(&file).unwrap_err(),
            AuthError::Credentials
        );
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::write(&file, vec![b'x'; MAX_BYTES + 1]).unwrap();
        assert_eq!(
            SlackOidcCredentials::load(&file).unwrap_err(),
            AuthError::Credentials
        );
        assert_eq!(
            SlackOidcCredentials::load(&root).unwrap_err(),
            AuthError::Credentials
        );
        std::fs::remove_file(link).unwrap();
        std::fs::remove_file(file).unwrap();
        std::fs::remove_dir(root).unwrap();
    }
}
