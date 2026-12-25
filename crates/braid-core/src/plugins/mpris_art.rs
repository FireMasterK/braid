//! Artwork files: the local files served as MPRIS album art, and the cache
//! that holds the artwork a peer sends us.
//!
//! Album art travels as a payload announced by a `kdeconnect.mpris` packet. A
//! player's `mpris:artUrl` is a file URI on the side that owns the player, so
//! the other side has to fetch the bytes and repoint the URL at its own copy.
//! Cached files are named by the SHA-256 of the remote URL: the URL identifies
//! the artwork, and hashing keeps a peer from steering a write outside the
//! cache directory.

use std::path::{Path, PathBuf};
use std::time::Duration;

use url::Url;

use crate::transfer::sha256_bytes;

/// The largest artwork payload braid sends or accepts.
///
/// The transfer layer allows multi-gigabyte payloads; a cover image has no
/// reason to approach even this ceiling, and a lying peer should not be able to
/// fill the cache with one track.
pub const MAX_ART_SIZE: u64 = 16 * 1024 * 1024;

/// How long an artwork payload may take to move.
pub const ART_TIMEOUT: Duration = Duration::from_secs(30);

/// How long an unused cached artwork file is kept.
pub const ART_MAX_AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// The directory artwork from peers is cached in.
pub fn cache_dir(config_dir: &Path) -> PathBuf {
    config_dir.join("cache/mpris")
}

/// The cache file a remote URL's artwork belongs in.
pub fn cache_path(config_dir: &Path, url: &str) -> PathBuf {
    cache_dir(config_dir).join(cache_key(url))
}

/// The file name a remote URL's artwork is cached under.
pub fn cache_key(url: &str) -> String {
    sha256_bytes(url.as_bytes())
}

/// The `file://` URI for a cached artwork file, in the spelling MPRIS clients
/// and the wire both expect.
pub fn file_url(path: &Path) -> Option<String> {
    Url::from_file_path(path).ok().map(|url| url.to_string())
}

/// Whether a URL points at something only the peer can open.
///
/// `http(s)` artwork is reachable from both sides, so it is passed through
/// untouched rather than transferred; every other spelling (`file://`,
/// `kdeconnect://`, `content://`) has to come over a payload.
pub fn is_remote_url(url: &str) -> bool {
    Url::parse(url).is_ok_and(|url| matches!(url.scheme(), "http" | "https"))
}

/// Whether a request names the artwork the player is currently showing.
///
/// `file://` URLs are compared by the path they name, so an escaped spelling
/// and a plain one are the same artwork; anything else is compared as a parsed
/// URL, which normalises escaping.
pub fn same_artwork(left: &str, right: &str) -> bool {
    if left == right {
        return true;
    }
    let (Ok(left), Ok(right)) = (Url::parse(left), Url::parse(right)) else {
        return false;
    };
    if left.scheme() == "file" && right.scheme() == "file" {
        return match (left.to_file_path(), right.to_file_path()) {
            (Ok(left), Ok(right)) => left == right,
            _ => false,
        };
    }
    left == right
}

/// Why a local file cannot be sent as artwork.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArtError {
    /// Not a `file://` URL, so braid cannot open it at all.
    NotALocalFile,
    /// The file is gone or unreadable.
    Missing,
    /// Larger than [`MAX_ART_SIZE`].
    TooLarge,
    /// Empty, or not an image format braid recognises.
    NotAnImage,
}

impl std::fmt::Display for ArtError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let reason = match self {
            ArtError::NotALocalFile => "not a local file URL",
            ArtError::Missing => "missing or unreadable",
            ArtError::TooLarge => "larger than the artwork limit",
            ArtError::NotAnImage => "not a recognised image",
        };
        f.write_str(reason)
    }
}

/// The file a player's `mpris:artUrl` names, if it is one braid may send.
pub async fn local_art_file(url: &str) -> Result<PathBuf, ArtError> {
    let Ok(parsed) = Url::parse(url) else {
        return Err(ArtError::NotALocalFile);
    };
    if parsed.scheme() != "file" {
        return Err(ArtError::NotALocalFile);
    }
    let path = parsed.to_file_path().map_err(|_| ArtError::NotALocalFile)?;
    let metadata = tokio::fs::metadata(&path).await.map_err(|_| ArtError::Missing)?;
    if !metadata.is_file() {
        return Err(ArtError::Missing);
    }
    if metadata.len() > MAX_ART_SIZE {
        return Err(ArtError::TooLarge);
    }
    Ok(path)
}

/// Read a player's artwork, rejecting anything that is not a plausible image.
pub async fn read_local_art(url: &str) -> Result<Vec<u8>, ArtError> {
    let path = local_art_file(url).await?;
    let bytes = tokio::fs::read(&path).await.map_err(|_| ArtError::Missing)?;
    if bytes.len() as u64 > MAX_ART_SIZE {
        return Err(ArtError::TooLarge);
    }
    if !is_image(&bytes) {
        return Err(ArtError::NotAnImage);
    }
    Ok(bytes)
}

/// Store artwork a peer sent, returning the cache file it now lives in.
pub async fn store_art(config_dir: &Path, url: &str, bytes: &[u8]) -> std::io::Result<PathBuf> {
    let directory = cache_dir(config_dir);
    tokio::fs::create_dir_all(&directory).await?;
    let path = directory.join(cache_key(url));
    tokio::fs::write(&path, bytes).await?;
    Ok(path)
}

/// Whether bytes start with the magic number of an image format.
///
/// The payload's own type is whatever the peer says it is; a cover image is
/// only ever handed to an image loader, so refusing obvious non-images keeps a
/// peer from parking arbitrary content in the cache.
pub fn is_image(bytes: &[u8]) -> bool {
    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";
    const JPEG: &[u8] = b"\xff\xd8\xff";
    const GIF87: &[u8] = b"GIF87a";
    const GIF89: &[u8] = b"GIF89a";
    const BMP: &[u8] = b"BM";

    bytes.starts_with(PNG)
        || bytes.starts_with(JPEG)
        || bytes.starts_with(GIF87)
        || bytes.starts_with(GIF89)
        || bytes.starts_with(BMP)
        // RIFF containers carry the real type at offset 8.
        || (bytes.len() > 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP")
}

/// Drop cached files that have not been used for `max_age`.
///
/// Caches keyed by a peer's URL or hash gain a file with every new track or
/// notification; without a sweep a long-lived installation would accumulate
/// them forever.
pub async fn prune_cache(directory: &Path, max_age: Duration) {
    let Ok(mut entries) = tokio::fs::read_dir(directory).await else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let Ok(metadata) = entry.metadata().await else {
            continue;
        };
        let Ok(modified) = metadata.modified() else {
            continue;
        };
        if modified.elapsed().map(|age| age > max_age).unwrap_or(false) {
            let _ = tokio::fs::remove_file(entry.path()).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png() -> Vec<u8> {
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        bytes.extend_from_slice(b"not a real png, but a valid signature");
        bytes
    }

    #[test]
    fn recognises_the_formats_players_use() {
        assert!(is_image(&png()));
        assert!(is_image(b"\xff\xd8\xff\xe0rest"));
        assert!(is_image(b"GIF89a...."));
        assert!(is_image(b"RIFF\x24\x00\x00\x00WEBPVP8 "));
        assert!(!is_image(b""));
        assert!(!is_image(b"plain text"));
        assert!(!is_image(b"RIFF\x24\x00\x00\x00WAVEfmt "));
    }

    #[test]
    fn compares_artwork_the_way_the_wire_does() {
        assert!(same_artwork("file:///tmp/art.png", "file:///tmp/art.png"));
        // An escaped spelling names the same file.
        assert!(same_artwork("file:///tmp/a%20b.png", "file:///tmp/a b.png"));
        assert!(!same_artwork("file:///tmp/a.png", "file:///tmp/b.png"));
        // A path is not the same artwork as an unrelated URL.
        assert!(!same_artwork("kdeconnect://art/1", "kdeconnect://art/2"));
        assert!(same_artwork("https://example.org/a.jpg", "https://example.org/a.jpg"));
        assert!(!same_artwork("not a url", "file:///tmp/a.png"));
    }

    #[test]
    fn tells_remote_urls_apart() {
        assert!(is_remote_url("https://example.org/a.jpg"));
        assert!(is_remote_url("http://example.org/a.jpg"));
        assert!(!is_remote_url("file:///tmp/a.png"));
        assert!(!is_remote_url("kdeconnect://art/1"));
        assert!(!is_remote_url("not a url"));
    }

    #[test]
    fn cache_files_are_named_by_the_url() {
        assert_eq!(cache_key("file:///a.png"), sha256_bytes(b"file:///a.png"));
        assert_ne!(cache_key("file:///a.png"), cache_key("file:///b.png"));
        // No path separators can reach the file name from the URL.
        assert!(!cache_key("file:///../../etc/passwd").contains('/'));
    }

    #[tokio::test]
    async fn validates_local_artwork() {
        let directory = tempfile::tempdir().unwrap();
        let good = directory.path().join("art.png");
        tokio::fs::write(&good, png()).await.unwrap();
        let good_url = file_url(&good).unwrap();

        assert_eq!(local_art_file(&good_url).await, Ok(good.clone()));
        assert_eq!(read_local_art(&good_url).await, Ok(png()));

        let text = directory.path().join("art.txt");
        tokio::fs::write(&text, b"not an image").await.unwrap();
        let text_url = file_url(&text).unwrap();
        assert_eq!(read_local_art(&text_url).await, Err(ArtError::NotAnImage));

        assert_eq!(
            local_art_file(&file_url(&directory.path().join("gone.png")).unwrap()).await,
            Err(ArtError::Missing)
        );
        assert_eq!(local_art_file("https://example.org/a.jpg").await, Err(ArtError::NotALocalFile));
        assert_eq!(local_art_file("kdeconnect://art/1").await, Err(ArtError::NotALocalFile));
        assert_eq!(local_art_file("not a url").await, Err(ArtError::NotALocalFile));
    }

    #[tokio::test]
    async fn stores_and_prunes_cached_artwork() {
        let directory = tempfile::tempdir().unwrap();
        let path = store_art(directory.path(), "kdeconnect://art/1", &png()).await.unwrap();
        assert_eq!(path, cache_path(directory.path(), "kdeconnect://art/1"));
        assert_eq!(tokio::fs::read(&path).await.unwrap(), png());

        // A sweep with no age to spare removes everything.
        prune_cache(&cache_dir(directory.path()), Duration::ZERO).await;
        assert!(!path.exists());
    }
}
