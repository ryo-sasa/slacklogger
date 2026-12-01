//! Who may see the mention statistics: Slack user IDs in a private file.
//!
//! One ID per line; blank lines and lines starting with `#` are ignored. The
//! environment variable names the file, which is read on every request. Nobody
//! may see the statistics when the variable is unset, the file is not a
//! readable private file, or any other line is not a Slack user ID.

use std::{collections::BTreeSet, path::PathBuf};

use crate::browser_runtime::{read_private_file, slack_id};

pub const FILE_VARIABLE: &str = "SLACKLOGGER_MENTION_VIEWERS_FILE";
const MAX_FILE_BYTES: usize = 64 * 1024;

#[derive(Clone, Debug, Default)]
pub struct MentionViewers(Option<PathBuf>);

impl MentionViewers {
    pub fn new(file: PathBuf) -> Self {
        Self(Some(file))
    }

    pub(crate) fn from_environment() -> Self {
        Self(std::env::var_os(FILE_VARIABLE).map(PathBuf::from))
    }

    /// The number of listed people, or `None` when the list cannot be used.
    pub fn count(&self) -> Option<usize> {
        self.listed().map(|listed| listed.len())
    }

    pub fn allows(&self, slack_user_id: &str) -> bool {
        self.listed()
            .is_some_and(|listed| listed.contains(slack_user_id))
    }

    fn listed(&self) -> Option<BTreeSet<String>> {
        let bytes = read_private_file(self.0.as_deref()?, MAX_FILE_BYTES).ok()?;
        std::str::from_utf8(&bytes)
            .ok()?
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .map(|id| (slack_id(id, b'U') || slack_id(id, b'W')).then(|| id.to_owned()))
            .collect()
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::{fs, os::unix::fs::PermissionsExt};

    use super::*;

    fn write(file: &std::path::Path, content: &str, mode: u32) {
        fs::write(file, content).unwrap();
        fs::set_permissions(file, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn only_a_private_well_formed_list_allows_anyone() {
        let directory = std::env::temp_dir().canonicalize().unwrap().join(format!(
            "slacklogger-mention-viewers-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir(&directory).unwrap();
        let file = directory.join("viewers.txt");
        let viewers = MentionViewers::new(file.clone());
        let nobody = |viewers: &MentionViewers| {
            assert_eq!(viewers.count(), None);
            assert!(!viewers.allows("USYNTHETIC01"));
        };

        nobody(&MentionViewers::default());
        nobody(&viewers);

        write(
            &file,
            "# synthetic\n\nUSYNTHETIC01\r\n  WSYNTHETIC02  \nUSYNTHETIC01\n",
            0o600,
        );
        assert_eq!(viewers.count(), Some(2));
        assert!(viewers.allows("USYNTHETIC01") && viewers.allows("WSYNTHETIC02"));
        for other in ["USYNTHETIC0", "usynthetic01", "# synthetic", "", "U"] {
            assert!(!viewers.allows(other), "{other}");
        }

        // The list is read again each time.
        write(&file, "WSYNTHETIC02\n", 0o600);
        assert!(!viewers.allows("USYNTHETIC01") && viewers.allows("WSYNTHETIC02"));
        write(&file, "# nobody yet\n", 0o600);
        assert_eq!(viewers.count(), Some(0));

        // One bad line, another file type or a shared file turns the list off.
        for bad in [
            "USYNTHETIC01\nsomeone@example.test\n",
            "USYNTHETIC01 # name\n",
            "USYNTHETIC01,WSYNTHETIC02\n",
            "CSYNTHETIC01\nUSYNTHETIC01\n",
        ] {
            write(&file, bad, 0o600);
            nobody(&viewers);
        }
        for mode in [0o644, 0o640, 0o660, 0o000] {
            write(&file, "USYNTHETIC01\n", mode);
            nobody(&viewers);
            fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        }
        write(&file, &"#".repeat(MAX_FILE_BYTES + 1), 0o600);
        nobody(&viewers);

        write(&file, "USYNTHETIC01\n", 0o600);
        let link = directory.join("link.txt");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        nobody(&MentionViewers::new(link));
        nobody(&MentionViewers::new(PathBuf::from("viewers.txt")));
        nobody(&MentionViewers::new(directory.clone()));

        fs::remove_dir_all(directory).unwrap();
    }
}
