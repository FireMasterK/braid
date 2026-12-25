//! Clipboard synchronisation.

use serde::{Deserialize, Serialize};

/// `kdeconnect.clipboard` — a clipboard update, and `kdeconnect.clipboard.connect`
/// — the initial sync performed right after connecting.
///
/// Both share the same body; they differ only in when they are sent, so one
/// type covers them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Clipboard {
    /// The clipboard text.
    #[serde(default)]
    pub content: String,
    /// Unix *milliseconds*. Peers use it to discard stale updates that arrive
    /// out of order: a `kdeconnect.clipboard.connect` whose timestamp is older
    /// than the local one is ignored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<i64>,
}

impl Clipboard {
    /// A plain update.
    pub fn new(content: impl Into<String>) -> Self {
        Self { content: content.into(), timestamp: None }
    }

    /// An update stamped with the current time.
    pub fn stamped(content: impl Into<String>) -> Self {
        Self { content: content.into(), timestamp: Some(crate::packet::now_ms()) }
    }

    /// Returns `true` when this update is newer than `other_ms`.
    pub fn is_newer_than(&self, other_ms: i64) -> bool {
        match self.timestamp {
            Some(timestamp) => timestamp > other_ms,
            // An unstamped update cannot be ordered, so always accept it.
            None => true,
        }
    }
}

/// `kdeconnect.clipboard.file` — a copied image or file.
///
/// The bytes travel over the payload channel; the body only names them. This
/// is the shape KDE Connect peers use for image and file clipboard sync, and a
/// receiver turns it back into a clipboard entry.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardFile {
    /// Base name of the file being transferred.
    #[serde(default)]
    pub filename: String,
}

impl ClipboardFile {
    /// A file update for `filename`.
    pub fn new(filename: impl Into<String>) -> Self {
        Self { filename: filename.into() }
    }

    /// The safe base name for an incoming file.
    ///
    /// Peers are not trusted with path separators or traversal sequences.
    pub fn safe_filename(&self) -> Option<String> {
        let base = self.filename.rsplit(['/', '\\']).next().unwrap_or(&self.filename).trim();
        if base.is_empty() || base == "." || base == ".." {
            return None;
        }
        Some(base.replace('\0', ""))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_paths_from_incoming_filenames() {
        assert_eq!(
            ClipboardFile::new("../../etc/passwd").safe_filename().as_deref(),
            Some("passwd")
        );
        assert_eq!(ClipboardFile::new("a/b.png").safe_filename().as_deref(), Some("b.png"));
        assert_eq!(ClipboardFile::new("..").safe_filename(), None);
        assert_eq!(ClipboardFile::new("  ").safe_filename(), None);
    }

    #[test]
    fn unstamped_updates_omit_the_timestamp() {
        let json = serde_json::to_value(Clipboard::new("hi")).unwrap();
        assert_eq!(json, serde_json::json!({"content": "hi"}));
    }

    #[test]
    fn ordering_prefers_stamped_updates() {
        let stamped = Clipboard::stamped("hi");
        assert!(stamped.is_newer_than(0));
        assert!(!stamped.is_newer_than(i64::MAX));

        let unstamped = Clipboard::new("hi");
        assert!(unstamped.is_newer_than(i64::MAX));
    }

    #[test]
    fn parsing_tolerates_a_missing_content() {
        let clipboard: Clipboard = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(clipboard.content, "");
    }
}
