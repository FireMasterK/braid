//! File, URL and text sharing.

use serde::{Deserialize, Serialize};

/// What kind of thing a `kdeconnect.share.request` carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShareKind {
    /// A file, accompanied by a payload.
    File,
    /// Plain text.
    Text,
    /// A URL.
    Url,
    /// Nothing recognisable.
    Unknown,
}

/// `kdeconnect.share.request` — a file, URL or snippet of text.
///
/// Exactly one of `filename` / `text` / `url` is set. A file share is always
/// accompanied by `payloadSize` and `payloadTransferInfo` at the top level and,
/// in practice, a `payloadHash` digest in the body so the receiver can verify
/// the bytes it wrote.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Share {
    /// Base name of the file being transferred.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
    /// A text snippet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// A URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// SHA-256 digest of the payload, hex encoded.
    #[serde(rename = "payloadHash", default, skip_serializing_if = "Option::is_none")]
    pub payload_hash: Option<String>,
    /// Ask the receiver to open the file once it has arrived.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open: Option<bool>,
    /// When the file was created, in Unix milliseconds.
    #[serde(rename = "creationTime", default, skip_serializing_if = "Option::is_none")]
    pub creation_time: Option<i64>,
    /// When the file was last modified, in Unix milliseconds.
    ///
    /// A receiver restores this onto the file it writes so timestamps survive
    /// the round trip.
    #[serde(rename = "lastModified", default, skip_serializing_if = "Option::is_none")]
    pub last_modified: Option<i64>,
    /// How many files the sender is about to share in this batch.
    ///
    /// Present on every packet of a multi-file share, so a receiver that joined
    /// part way still knows the size of the batch.
    #[serde(rename = "numberOfFiles", default, skip_serializing_if = "Option::is_none")]
    pub number_of_files: Option<i64>,
    /// The batch's combined payload size, in bytes.
    #[serde(rename = "totalPayloadSize", default, skip_serializing_if = "Option::is_none")]
    pub total_payload_size: Option<i64>,
}

/// `kdeconnect.share.request.update` — announce a multi-file batch.
///
/// Sent once before the individual `kdeconnect.share.request` packets so the
/// receiver can show one progress bar for the whole batch instead of one per
/// file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShareRequestUpdate {
    /// How many files follow.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub number_of_files: Option<i64>,
    /// The size of every file in the batch, in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_payload_size: Option<i64>,
}

impl Share {
    /// A file share. The caller is responsible for attaching payload metadata.
    pub fn file(filename: impl Into<String>) -> Self {
        Self { filename: Some(filename.into()), ..Self::default() }
    }

    /// A text share.
    pub fn text(text: impl Into<String>) -> Self {
        Self { text: Some(text.into()), ..Self::default() }
    }

    /// A URL share.
    pub fn url(url: impl Into<String>) -> Self {
        Self { url: Some(url.into()), ..Self::default() }
    }

    /// Classify this share.
    pub fn kind(&self) -> ShareKind {
        if self.filename.is_some() {
            ShareKind::File
        } else if self.text.is_some() {
            ShareKind::Text
        } else if self.url.is_some() {
            ShareKind::Url
        } else {
            ShareKind::Unknown
        }
    }

    /// The safe base name for an incoming file.
    ///
    /// Peers are not trusted with path separators or traversal sequences.
    pub fn safe_filename(&self) -> Option<String> {
        let raw = self.filename.as_deref()?;
        let base = raw.rsplit(['/', '\\']).next().unwrap_or(raw).trim();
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
    fn classifies_each_share_kind() {
        assert_eq!(Share::file("a.txt").kind(), ShareKind::File);
        assert_eq!(Share::text("hi").kind(), ShareKind::Text);
        assert_eq!(Share::url("https://x").kind(), ShareKind::Url);
        assert_eq!(Share::default().kind(), ShareKind::Unknown);
    }

    #[test]
    fn omits_unset_members() {
        let json = serde_json::to_value(Share::text("hi")).unwrap();
        assert_eq!(json, serde_json::json!({"text": "hi"}));
    }

    #[test]
    fn strips_paths_from_incoming_filenames() {
        let share = Share::file("../../etc/passwd");
        assert_eq!(share.safe_filename().as_deref(), Some("passwd"));

        let share = Share::file("sub/dir/photo.jpg");
        assert_eq!(share.safe_filename().as_deref(), Some("photo.jpg"));

        assert_eq!(Share::file("..").safe_filename(), None);
        assert_eq!(Share::file("   ").safe_filename(), None);
        assert_eq!(Share::default().safe_filename(), None);
    }

    #[test]
    fn a_batch_carries_its_totals() {
        let update =
            ShareRequestUpdate { number_of_files: Some(3), total_payload_size: Some(4096) };
        let json = serde_json::to_value(&update).unwrap();
        assert_eq!(json, serde_json::json!({"numberOfFiles": 3, "totalPayloadSize": 4096}));

        let mut share = Share::file("a.txt");
        share.number_of_files = Some(3);
        share.total_payload_size = Some(4096);
        share.last_modified = Some(1_700_000_000_000);
        share.creation_time = Some(1_600_000_000_000);
        let json = serde_json::to_value(&share).unwrap();
        assert_eq!(json["numberOfFiles"], 3);
        assert_eq!(json["totalPayloadSize"], 4096);
        assert_eq!(json["lastModified"], 1_700_000_000_000_i64);
        assert_eq!(json["creationTime"], 1_600_000_000_000_i64);
    }

    #[test]
    fn keeps_the_payload_hash_in_the_body() {
        let mut share = Share::file("a.txt");
        share.payload_hash = Some("deadbeef".into());
        let json = serde_json::to_value(&share).unwrap();
        assert_eq!(json["payloadHash"], "deadbeef");
    }
}
