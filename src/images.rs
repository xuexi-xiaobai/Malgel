//! Resolves the image URLs a document references.
//!
//! Markdown files usually point at images relative to themselves
//! (`![diagram](assets/diagram.png)`), which only makes sense once the
//! document's folder is known. Remote URLs load through GPUI's HTTP client
//! and `data:` URLs are decoded once and cached.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
};

use gpui_kit::{Image, ImageFormat, ImageSource, SharedUri};

use crate::analysis::content_hash;

/// Resolve `url` for display, relative to `base_dir` when it is a local path.
pub fn resolve(url: &SharedUri, base_dir: Option<&Path>) -> ImageSource {
    let raw = url.as_ref();
    if let Some(data) = raw.strip_prefix("data:") {
        return decode_data_url(data)
            .map(ImageSource::Image)
            .unwrap_or_else(|| url.clone().into());
    }
    match local_path(raw, base_dir) {
        Some(path) => ImageSource::from(path),
        None => url.clone().into(),
    }
}

/// The file an image URL refers to, or `None` for remote URLs.
pub fn local_path(url: &str, base_dir: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = url.strip_prefix("file://") {
        return Some(PathBuf::from(percent_decode(path)));
    }
    if url.contains("://") || url.starts_with("//") || url.starts_with("mailto:") {
        return None;
    }
    // Drop a query or fragment; neither names part of a local file.
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let path = PathBuf::from(percent_decode(path));
    if path.is_absolute() {
        return Some(path);
    }
    Some(match base_dir {
        Some(dir) => dir.join(path),
        None => std::env::current_dir().ok()?.join(path),
    })
}

/// An image embedded into an exported document.
pub struct ImageData {
    pub bytes: Vec<u8>,
    /// Lowercase file extension naming the format: `png`, `jpg`, `gif`,
    /// `webp`, `svg` or `bmp`.
    pub extension: &'static str,
}

/// Read the image `url` points at, for embedding into an export. Remote
/// images are not fetched; exports stay offline and deterministic.
pub fn load(url: &str, base_dir: Option<&Path>) -> Option<ImageData> {
    let bytes = match url.strip_prefix("data:") {
        Some(data) => data_url_bytes(data)?.0,
        None => std::fs::read(local_path(url, base_dir)?).ok()?,
    };
    let extension = sniff_format(&bytes)?;
    Some(ImageData { bytes, extension })
}

/// Identify an image format from its first bytes.
fn sniff_format(bytes: &[u8]) -> Option<&'static str> {
    let head = &bytes[..bytes.len().min(512)];
    Some(if head.starts_with(b"\x89PNG") {
        "png"
    } else if head.starts_with(&[0xFF, 0xD8, 0xFF]) {
        "jpg"
    } else if head.starts_with(b"GIF8") {
        "gif"
    } else if head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"WEBP" {
        "webp"
    } else if head.starts_with(b"BM") {
        "bmp"
    } else if String::from_utf8_lossy(head).contains("<svg") {
        "svg"
    } else {
        return None;
    })
}

/// The bytes and MIME type of a `data:` URL (without the `data:` prefix).
fn data_url_bytes(data: &str) -> Option<(Vec<u8>, &str)> {
    let (meta, payload) = data.split_once(',')?;
    let mime = meta.split(';').next()?;
    let bytes = if meta.ends_with(";base64") {
        decode_base64(payload)?
    } else {
        percent_decode(payload).into_bytes()
    };
    Some((bytes, mime))
}

const DATA_URL_CACHE_MAX_ENTRIES: usize = 128;
const DATA_URL_CACHE_MAX_BYTES: usize = 32 * 1024 * 1024;

struct CachedDataImage {
    image: Arc<Image>,
    bytes: usize,
    last_used: u64,
}

struct DataUrlCache {
    entries: HashMap<u64, CachedDataImage>,
    total_bytes: usize,
    clock: u64,
    max_entries: usize,
    max_bytes: usize,
}

impl DataUrlCache {
    fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            total_bytes: 0,
            clock: 0,
            max_entries,
            max_bytes,
        }
    }

    fn next_tick(&mut self) -> u64 {
        self.clock += 1;
        self.clock
    }

    fn get(&mut self, key: u64) -> Option<Arc<Image>> {
        let tick = self.clock + 1;
        let entry = self.entries.get_mut(&key)?;
        self.clock = tick;
        entry.last_used = tick;
        Some(entry.image.clone())
    }

    fn insert(&mut self, key: u64, image: Arc<Image>, bytes: usize) {
        if self.max_entries == 0 || bytes > self.max_bytes {
            return;
        }
        if let Some(old) = self.entries.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(old.bytes);
        }
        let tick = self.next_tick();
        self.entries.insert(
            key,
            CachedDataImage {
                image,
                bytes,
                last_used: tick,
            },
        );
        self.total_bytes += bytes;
        while self.entries.len() > self.max_entries || self.total_bytes > self.max_bytes {
            let Some(evict_key) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(k, _)| *k)
            else {
                break;
            };
            if let Some(removed) = self.entries.remove(&evict_key) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
            }
        }
    }
}

fn decode_data_url(data: &str) -> Option<Arc<Image>> {
    static CACHE: OnceLock<Mutex<DataUrlCache>> = OnceLock::new();
    let key = content_hash(data);
    let cache = CACHE.get_or_init(|| {
        Mutex::new(DataUrlCache::new(
            DATA_URL_CACHE_MAX_ENTRIES,
            DATA_URL_CACHE_MAX_BYTES,
        ))
    });
    if let Some(image) = cache.lock().ok()?.get(key) {
        return Some(image);
    }

    let (bytes, mime) = data_url_bytes(data)?;
    let format = ImageFormat::from_mime_type(mime)
        .or_else(|| (mime == "image/svg").then_some(ImageFormat::Svg))?;

    let byte_len = bytes.len();
    let image = Arc::new(Image::from_bytes(format, bytes));
    if let Ok(mut cache) = cache.lock() {
        cache.insert(key, image.clone(), byte_len);
    }
    Some(image)
}

fn decode_base64(input: &str) -> Option<Vec<u8>> {
    fn value(byte: u8) -> Option<u32> {
        Some(match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return None,
        } as u32)
    }

    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buffer = 0u32;
    let mut bits = 0;
    for byte in input.bytes() {
        if byte == b'=' {
            break;
        }
        if byte.is_ascii_whitespace() {
            continue;
        }
        buffer = (buffer << 6) | value(byte)?;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1;
        }
    }
    Some(out)
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut ix = 0;
    while ix < bytes.len() {
        let hex = |byte: u8| (byte as char).to_digit(16);
        if bytes[ix] == b'%'
            && ix + 2 < bytes.len()
            && let (Some(high), Some(low)) = (hex(bytes[ix + 1]), hex(bytes[ix + 2]))
        {
            out.push((high * 16 + low) as u8);
            ix += 3;
            continue;
        }
        out.push(bytes[ix]);
        ix += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| input.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_relative_paths_against_the_document() {
        let base = Path::new("/docs/guide");
        assert_eq!(
            local_path("img/a%20b.png?raw=1", Some(base)),
            Some(PathBuf::from("/docs/guide/img/a b.png"))
        );
        assert_eq!(
            local_path("/abs/x.png", Some(base)),
            Some(PathBuf::from("/abs/x.png"))
        );
        assert_eq!(
            local_path("file:///tmp/x.png", Some(base)),
            Some(PathBuf::from("/tmp/x.png"))
        );
        assert_eq!(local_path("https://example.com/x.png", Some(base)), None);
    }

    #[test]
    fn loads_images_for_export() {
        let png = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
        let image = load(png, None).unwrap();
        assert_eq!(image.extension, "png");
        assert!(load("https://example.com/a.png", None).is_none());
        assert!(load("missing.png", Some(Path::new("/nonexistent"))).is_none());
    }

    #[test]
    fn decodes_base64() {
        assert_eq!(decode_base64("aGVsbG8=").unwrap(), b"hello");
        assert_eq!(decode_base64("aGk").unwrap(), b"hi");
        assert!(decode_base64("a$b").is_none());
    }

    fn test_image(seed: u8, len: usize) -> Arc<Image> {
        Arc::new(Image::from_bytes(ImageFormat::Png, vec![seed; len]))
    }

    #[test]
    fn data_url_cache_evicts_lru_by_entry_count() {
        let mut cache = DataUrlCache::new(2, 1024);
        cache.insert(1, test_image(1, 4), 4);
        cache.insert(2, test_image(2, 4), 4);
        assert!(cache.get(1).is_some());
        cache.insert(3, test_image(3, 4), 4);
        assert!(cache.get(1).is_some());
        assert!(cache.get(2).is_none());
        assert!(cache.get(3).is_some());
        assert_eq!(cache.total_bytes, 8);
    }

    #[test]
    fn data_url_cache_evicts_lru_by_byte_budget() {
        let mut cache = DataUrlCache::new(10, 10);
        cache.insert(1, test_image(1, 4), 4);
        cache.insert(2, test_image(2, 4), 4);
        assert!(cache.get(1).is_some());
        cache.insert(3, test_image(3, 5), 5);
        assert!(cache.get(1).is_some());
        assert!(cache.get(2).is_none());
        assert!(cache.get(3).is_some());
        assert_eq!(cache.total_bytes, 9);
    }

    #[test]
    fn data_url_cache_skips_oversized_entry_without_evicting() {
        let mut cache = DataUrlCache::new(4, 10);
        cache.insert(1, test_image(1, 6), 6);
        cache.insert(2, test_image(2, 12), 12);
        assert!(cache.get(1).is_some());
        assert!(cache.get(2).is_none());
        assert_eq!(cache.total_bytes, 6);
    }

    #[test]
    fn data_url_cache_replaces_existing_key_byte_count() {
        let mut cache = DataUrlCache::new(4, 10);
        cache.insert(1, test_image(1, 4), 4);
        cache.insert(1, test_image(1, 7), 7);
        assert_eq!(cache.entries.len(), 1);
        assert_eq!(cache.total_bytes, 7);
    }
}
