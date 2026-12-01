//! Classification of stored plaintext by its leading bytes and encoding.
//!
//! This is the only place that decides `content_kind`. The kind never makes a
//! file renderable on its own: the delivery layer also requires an image MIME
//! type from Slack and a size limit before it serves an image inline.

/// Bytes kept from the start of a file for signature checks.
const HEAD_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ContentKind {
    Png,
    Jpeg,
    Gif,
    Webp,
    Pdf,
    Text,
    Ooxml,
    Zip,
    Ole,
    Other,
}

impl ContentKind {
    pub const ALL: [ContentKind; 10] = [
        Self::Png,
        Self::Jpeg,
        Self::Gif,
        Self::Webp,
        Self::Pdf,
        Self::Text,
        Self::Ooxml,
        Self::Zip,
        Self::Ole,
        Self::Other,
    ];

    /// The value stored in the database.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpeg",
            Self::Gif => "gif",
            Self::Webp => "webp",
            Self::Pdf => "pdf",
            Self::Text => "text",
            Self::Ooxml => "ooxml",
            Self::Zip => "zip",
            Self::Ole => "ole",
            Self::Other => "other",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == value)
    }
}

/// Incremental classifier fed with consecutive plaintext chunks.
pub struct KindDetector {
    head: Vec<u8>,
    // Up to three bytes of an incomplete UTF-8 sequence at a chunk boundary.
    pending: Vec<u8>,
    text: bool,
    total: u64,
}

impl Default for KindDetector {
    fn default() -> Self {
        Self::new()
    }
}

impl KindDetector {
    pub fn new() -> Self {
        Self {
            head: Vec::new(),
            pending: Vec::new(),
            text: true,
            total: 0,
        }
    }

    pub fn update(&mut self, chunk: &[u8]) {
        self.total += chunk.len() as u64;
        if self.head.len() < HEAD_BYTES {
            let take = chunk.len().min(HEAD_BYTES - self.head.len());
            self.head.extend_from_slice(&chunk[..take]);
        }
        if self.text {
            self.check_utf8(chunk);
        }
    }

    fn check_utf8(&mut self, chunk: &[u8]) {
        if chunk.contains(&0) {
            self.text = false;
            return;
        }
        let joined;
        let bytes: &[u8] = if self.pending.is_empty() {
            chunk
        } else {
            let mut value = std::mem::take(&mut self.pending);
            value.extend_from_slice(chunk);
            joined = value;
            &joined
        };
        if let Err(error) = std::str::from_utf8(bytes) {
            if error.error_len().is_some() {
                self.text = false;
            } else {
                self.pending = bytes[error.valid_up_to()..].to_vec();
            }
        }
    }

    pub fn finish(&self) -> ContentKind {
        let head = self.head.as_slice();
        if head.starts_with(b"\x89PNG\r\n\x1a\n") {
            ContentKind::Png
        } else if head.starts_with(b"\xff\xd8\xff") {
            ContentKind::Jpeg
        } else if head.starts_with(b"GIF87a") || head.starts_with(b"GIF89a") {
            ContentKind::Gif
        } else if head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"WEBP" {
            ContentKind::Webp
        } else if head.starts_with(b"%PDF-") {
            ContentKind::Pdf
        } else if head.starts_with(b"PK\x03\x04") {
            // OOXML packages list the content types part near the start.
            if contains(head, b"[Content_Types].xml") {
                ContentKind::Ooxml
            } else {
                ContentKind::Zip
            }
        } else if head.starts_with(b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1") {
            ContentKind::Ole
        } else if self.total > 0 && self.text && self.pending.is_empty() {
            ContentKind::Text
        } else {
            ContentKind::Other
        }
    }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kind(chunks: &[&[u8]]) -> ContentKind {
        let mut detector = KindDetector::new();
        for chunk in chunks {
            detector.update(chunk);
        }
        detector.finish()
    }

    #[test]
    fn signatures_and_text_are_classified() {
        assert_eq!(kind(&[b"\x89PNG\r\n\x1a\nrest"]), ContentKind::Png);
        assert_eq!(kind(&[b"\xff\xd8\xff\xe0"]), ContentKind::Jpeg);
        assert_eq!(kind(&[b"GIF89a.."]), ContentKind::Gif);
        assert_eq!(kind(&[b"RIFF\x01\x00\x00\x00WEBPVP8 "]), ContentKind::Webp);
        assert_eq!(kind(&[b"RIFF\x01\x00\x00\x00WAVE"]), ContentKind::Other);
        assert_eq!(kind(&[b"%PDF-1.7"]), ContentKind::Pdf);
        assert_eq!(
            kind(&[b"PK\x03\x04....[Content_Types].xml...."]),
            ContentKind::Ooxml
        );
        assert_eq!(kind(&[b"PK\x03\x04....data.bin"]), ContentKind::Zip);
        assert_eq!(
            kind(&[b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1"]),
            ContentKind::Ole
        );
        // HTML and SVG are text; they are never images.
        assert_eq!(kind(&[b"<!doctype html><script>"]), ContentKind::Text);
        assert_eq!(
            kind(&[b"<svg xmlns='http://www.w3.org/2000/svg'/>"]),
            ContentKind::Text
        );
        assert_eq!(kind(&[b""]), ContentKind::Other);
        assert_eq!(kind(&[b"abc\0def"]), ContentKind::Other);
    }

    #[test]
    fn utf8_split_across_chunks_stays_text() {
        let text = "日本語の合成テキスト".as_bytes();
        for split in 1..text.len() {
            assert_eq!(kind(&[&text[..split], &text[split..]]), ContentKind::Text);
        }
        assert_eq!(kind(&[&text[..text.len() - 1]]), ContentKind::Other);
        assert_eq!(kind(&[b"ok", &[0xff, 0xfe]]), ContentKind::Other);
    }

    #[test]
    fn database_values_round_trip() {
        for value in ContentKind::ALL {
            assert_eq!(ContentKind::parse(value.as_str()), Some(value));
        }
        assert_eq!(ContentKind::parse("html"), None);
    }
}
