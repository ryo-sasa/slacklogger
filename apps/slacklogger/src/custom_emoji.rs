//! Custom emoji kept as private files beside the Web settings.
//!
//! `scripts/ops/fetch_custom_emoji.py` writes one directory per workspace, named
//! by its UUID: `index.json` and one image file per content, named by the
//! SHA-256 of that content. The Web holds no Slack bot token and never fetches
//! an image. A name in `hidden.txt` is not listed, and neither is any other name
//! of the same image. The files are read on every request.

use std::{
    collections::{BTreeMap, HashSet},
    io::ErrorKind,
    path::{Path, PathBuf},
};

use archive_adapters::avatars::{AvatarImage, MAX_AVATAR_BYTES};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::browser_runtime::read_private_file;

/// The directory name beside the Web settings file.
pub const DIRECTORY_NAME: &str = "custom-emoji";
const MAX_INDEX_BYTES: usize = 1024 * 1024;
const MAX_HIDDEN_BYTES: usize = 64 * 1024;

#[derive(Clone, Debug)]
pub struct CustomEmoji(PathBuf);

/// What the screen may show: custom names with an image, and custom names that
/// stand for a standard emoji.
#[derive(Debug, Default, Serialize)]
pub struct EmojiList {
    images: BTreeMap<String, String>,
    aliases: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Index {
    version: u32,
    images: BTreeMap<String, String>,
    aliases: BTreeMap<String, String>,
}

impl CustomEmoji {
    pub fn new(directory: PathBuf) -> Self {
        Self(directory)
    }

    /// Empty when there is no index, or when the index or an existing
    /// `hidden.txt` is not a readable private file.
    pub fn list(&self, workspace_id: Uuid) -> EmojiList {
        visible(&self.directory(workspace_id)).unwrap_or_default()
    }

    /// `None` unless a listed name has this image and the file is a private
    /// PNG, JPEG, GIF or WebP within the avatar limits.
    pub fn read(&self, workspace_id: Uuid, id: &str) -> Option<AvatarImage> {
        // The ID becomes a file name only after it matched a listed image.
        if !self.list(workspace_id).images.values().any(|v| v == id) {
            return None;
        }
        let path = self.directory(workspace_id).join(id);
        crate::workspace_icon::image(read_private_file(&path, MAX_AVATAR_BYTES).ok()?)
    }

    fn directory(&self, workspace_id: Uuid) -> PathBuf {
        self.0.join(workspace_id.hyphenated().to_string())
    }
}

fn is_image_id(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn hidden_names(path: &Path) -> Option<String> {
    match path.symlink_metadata() {
        Err(error) if error.kind() == ErrorKind::NotFound => Some(String::new()),
        // The private-file reader refuses empty files.
        Ok(metadata) if metadata.is_file() && metadata.len() == 0 => Some(String::new()),
        _ => String::from_utf8(read_private_file(path, MAX_HIDDEN_BYTES).ok()?).ok(),
    }
}

fn visible(directory: &Path) -> Option<EmojiList> {
    let bytes = read_private_file(&directory.join("index.json"), MAX_INDEX_BYTES).ok()?;
    let Index {
        version,
        mut images,
        mut aliases,
    } = serde_json::from_slice(&bytes).ok()?;
    if version != 1 {
        return None;
    }
    // An unreadable list of hidden names must not show what it meant to hide.
    let hidden = hidden_names(&directory.join("hidden.txt"))?;
    let hidden: HashSet<&str> = hidden
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    let hidden_images: HashSet<String> = hidden
        .iter()
        .filter_map(|name| images.get(*name).cloned())
        .collect();
    images.retain(|name, id| {
        is_image_id(id) && !hidden.contains(name.as_str()) && !hidden_images.contains(id)
    });
    aliases.retain(|name, _| !hidden.contains(name.as_str()));
    Some(EmojiList { images, aliases })
}

#[cfg(all(test, unix))]
mod tests {
    use std::{
        fs,
        os::unix::fs::{DirBuilderExt, PermissionsExt, symlink},
    };

    use super::*;

    const GIF: &[u8] = b"GIF89a\x01\x00\x01\x00\x80\x00\x00\x00\x00\x00\xff\xff\xff,\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x01D\x00;";

    struct Directory(PathBuf);

    impl Directory {
        fn new() -> Self {
            // The reader refuses symlinked ancestors, so resolve the temp root.
            let path = fs::canonicalize(std::env::temp_dir())
                .unwrap()
                .join(format!("slacklogger-emoji-{}", Uuid::new_v4()));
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

    fn id(c: char) -> String {
        std::iter::repeat_n(c, 64).collect()
    }

    fn names(list: &EmojiList) -> (Vec<&str>, Vec<&str>) {
        (
            list.images.keys().map(String::as_str).collect(),
            list.aliases.keys().map(String::as_str).collect(),
        )
    }

    #[test]
    fn lists_and_serves_only_visible_private_images_of_the_workspace() {
        let root = Directory::new();
        let emoji = CustomEmoji::new(root.0.clone());
        let workspace = Uuid::from_u128(1);
        let directory = root.0.join(workspace.to_string());
        assert_eq!(names(&emoji.list(workspace)), (vec![], vec![]), "no files");

        fs::DirBuilder::new()
            .mode(0o700)
            .create(&directory)
            .unwrap();
        let index = serde_json::json!({
            "version": 1,
            "images": { "合成_絵": id('a'), "synthetic_copy": id('a'), "synthetic_other": id('b'), "outside": "../secret" },
            "aliases": { "synthetic_yes": "+1" },
        })
        .to_string();
        let index_path = directory.join("index.json");
        write(&index_path, index.as_bytes(), 0o600);
        write(&directory.join(id('a')), GIF, 0o600);
        write(&directory.join(id('b')), b"<svg/>", 0o600);
        write(&directory.join(id('c')), GIF, 0o600);
        assert_eq!(
            names(&emoji.list(workspace)),
            (
                vec!["synthetic_copy", "synthetic_other", "合成_絵"],
                vec!["synthetic_yes"]
            )
        );
        assert_eq!(
            emoji.read(workspace, &id('a')).unwrap().content_type,
            "image/gif"
        );
        assert!(emoji.read(workspace, &id('b')).is_none(), "not an image");
        assert!(emoji.read(workspace, &id('c')).is_none(), "not listed");
        assert!(emoji.read(workspace, "../secret").is_none());
        assert!(emoji.read(workspace, "index.json").is_none());
        assert!(
            emoji.read(Uuid::from_u128(2), &id('a')).is_none(),
            "other workspace"
        );

        let hidden = directory.join("hidden.txt");
        write(&hidden, b"", 0o600);
        assert_eq!(names(&emoji.list(workspace)).0.len(), 3, "empty list");
        write(&hidden, "合成_絵\nsynthetic_yes\n".as_bytes(), 0o600);
        assert_eq!(
            names(&emoji.list(workspace)),
            (vec!["synthetic_other"], vec![]),
            "every name of a hidden image"
        );
        assert!(emoji.read(workspace, &id('a')).is_none(), "hidden");
        write(&hidden, b"synthetic_yes\n", 0o644);
        assert_eq!(
            names(&emoji.list(workspace)),
            (vec![], vec![]),
            "unreadable"
        );
        fs::remove_file(&hidden).unwrap();
        symlink(directory.join("absent"), &hidden).unwrap();
        assert_eq!(names(&emoji.list(workspace)), (vec![], vec![]), "symlink");
        fs::remove_file(&hidden).unwrap();

        write(&directory.join(id('a')), GIF, 0o644);
        assert!(
            emoji.read(workspace, &id('a')).is_none(),
            "readable by others"
        );

        for bytes in [&b"{"[..], br#"{"version":2,"images":{},"aliases":{}}"#] {
            write(&index_path, bytes, 0o600);
            assert_eq!(names(&emoji.list(workspace)), (vec![], vec![]));
        }
        write(&index_path, index.as_bytes(), 0o644);
        assert_eq!(names(&emoji.list(workspace)), (vec![], vec![]));
    }
}
