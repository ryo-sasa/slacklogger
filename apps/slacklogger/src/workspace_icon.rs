//! Workspace icons kept as private files beside the Web settings.
//!
//! `scripts/ops/fetch_workspace_icon.py` writes one file per workspace, named by
//! its UUID. The Web holds no Slack bot token and never fetches the image.

use std::path::PathBuf;

use archive_adapters::avatars::{AvatarImage, MAX_AVATAR_BYTES};
use uuid::Uuid;

use crate::browser_runtime::read_private_file;

/// The directory name beside the Web settings file.
pub const DIRECTORY_NAME: &str = "workspace-icons";

#[derive(Clone, Debug)]
pub struct WorkspaceIcons(PathBuf);

impl WorkspaceIcons {
    pub fn new(directory: PathBuf) -> Self {
        Self(directory)
    }

    /// `None` when there is no icon, or when the file is not a private (0600,
    /// own, single-link, no symlink) PNG, JPEG, GIF or WebP within the avatar
    /// limits. The screen then keeps its letter.
    pub fn read(&self, workspace_id: Uuid) -> Option<AvatarImage> {
        let path = self.0.join(workspace_id.hyphenated().to_string());
        let bytes = read_private_file(&path, MAX_AVATAR_BYTES).ok()?;
        image(bytes)
    }
}

/// The type comes from the stored bytes; the shared check then validates the
/// framing and the dimensions.
pub(crate) fn image(bytes: Vec<u8>) -> Option<AvatarImage> {
    let content_type = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if bytes.starts_with(&[0xff, 0xd8]) {
        "image/jpeg"
    } else if bytes.starts_with(b"GIF8") {
        "image/gif"
    } else if bytes.starts_with(b"RIFF") {
        "image/webp"
    } else {
        return None;
    };
    AvatarImage::new(content_type, bytes).ok()
}

#[cfg(all(test, unix))]
mod tests {
    use std::{
        fs,
        os::unix::fs::{DirBuilderExt, PermissionsExt, symlink},
        path::Path,
    };

    use super::*;

    const GIF: &[u8] = b"GIF89a\x01\x00\x01\x00\x80\x00\x00\x00\x00\x00\xff\xff\xff,\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x01D\x00;";

    struct Directory(PathBuf);

    impl Directory {
        fn new() -> Self {
            // The reader refuses symlinked ancestors, so resolve the temp root.
            let path = fs::canonicalize(std::env::temp_dir())
                .unwrap()
                .join(format!("slacklogger-icon-{}", Uuid::new_v4()));
            fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Directory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write(path: &Path, bytes: &[u8], mode: u32) {
        fs::write(path, bytes).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn serves_only_the_private_valid_image_of_the_named_workspace() {
        let directory = Directory::new();
        let icons = WorkspaceIcons::new(directory.0.clone());
        let id = Uuid::from_u128(1);
        let path = directory.0.join(id.to_string());
        assert!(icons.read(id).is_none(), "no file");

        write(&path, GIF, 0o600);
        let image = icons.read(id).expect("icon");
        assert_eq!(image.content_type, "image/gif");
        assert_eq!(image.bytes, GIF);
        assert!(icons.read(Uuid::from_u128(2)).is_none(), "other workspace");

        write(&path, GIF, 0o644);
        assert!(icons.read(id).is_none(), "readable by others");

        for bytes in [
            &b"<svg xmlns='http://www.w3.org/2000/svg'/>"[..],
            b"<html></html>",
            b"GIF89a",
            b"\x89PNG\r\n\x1a\nbroken",
            b"RIFF0000WAVE",
        ] {
            write(&path, bytes, 0o600);
            assert!(icons.read(id).is_none());
        }

        let mut oversized = GIF.to_vec();
        oversized.resize(MAX_AVATAR_BYTES + 1, 0x3b);
        write(&path, &oversized, 0o600);
        assert!(icons.read(id).is_none(), "oversized");

        fs::remove_file(&path).unwrap();
        let target = directory.0.join("target");
        write(&target, GIF, 0o600);
        symlink(&target, &path).unwrap();
        assert!(icons.read(id).is_none(), "symlink");

        let missing = WorkspaceIcons::new(directory.0.join("absent"));
        assert!(missing.read(id).is_none(), "no directory");
    }
}
