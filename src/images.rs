//! Resolves the image URLs a document references.
//!
//! Markdown files usually point at images relative to themselves
//! (`![diagram](assets/diagram.png)`), which only makes sense once the
//! document's folder is known. Remote URLs load through GPUI's HTTP client
//! and `data:` URLs are decoded once and cached.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, Mutex, OnceLock, Weak},
    task::{Context, Poll},
    time::UNIX_EPOCH,
};

use futures::channel::oneshot;

use gpui_kit::{
    App, Asset, Image, ImageCacheError, ImageFormat, ImageSource, RenderImage, SharedUri, Window,
};
use image::imageops::FilterType;

use crate::analysis::content_hash;

/// Maximum edge length (pixels) for decoded local preview images.
/// Matches a wide readable column on high-DPI displays without keeping
/// multi-thousand-pixel print figures resident in RAM.
const MAX_IMAGE_EDGE: u32 = 1400;
/// Maximum total pixels for a decoded local preview image (~3.0 MiB BGRA).
const MAX_IMAGE_PIXELS: u64 = 786_432;
/// Maximum number of local preview images read and decoded concurrently so
/// opening a paper with many print-resolution figures does not spike peak RAM.
const MAX_CONCURRENT_IMAGE_DECODES: usize = 2;

struct SemaphoreState {
    in_flight: usize,
    next_id: u64,
    waiters: VecDeque<(u64, oneshot::Sender<()>)>,
}

struct DecodeSemaphore {
    max_concurrent: usize,
    state: Mutex<SemaphoreState>,
}

impl DecodeSemaphore {
    fn new(max_concurrent: usize) -> Self {
        Self {
            max_concurrent: max_concurrent.max(1),
            state: Mutex::new(SemaphoreState {
                in_flight: 0,
                next_id: 0,
                waiters: VecDeque::new(),
            }),
        }
    }

    fn acquire(self: &Arc<Self>) -> AcquirePermit {
        let mut state = self.state.lock().expect("decode semaphore poisoned");
        if state.in_flight < self.max_concurrent {
            state.in_flight += 1;
            return AcquirePermit {
                sem: self.clone(),
                waiter_id: None,
                rx: None,
                completed: true,
                immediate: true,
            };
        }
        let id = state.next_id;
        state.next_id = state.next_id.wrapping_add(1);
        let (tx, rx) = oneshot::channel();
        state.waiters.push_back((id, tx));
        AcquirePermit {
            sem: self.clone(),
            waiter_id: Some(id),
            rx: Some(rx),
            completed: false,
            immediate: false,
        }
    }

    fn release(&self) {
        let mut state = self.state.lock().expect("decode semaphore poisoned");
        Self::release_locked(&mut state);
    }

    fn release_locked(state: &mut SemaphoreState) {
        while let Some((_, tx)) = state.waiters.pop_front() {
            // Keep `in_flight` unchanged while transferring the permit to a live waiter.
            if tx.send(()).is_ok() {
                return;
            }
        }
        state.in_flight = state.in_flight.saturating_sub(1);
    }
}

struct AcquirePermit {
    sem: Arc<DecodeSemaphore>,
    waiter_id: Option<u64>,
    rx: Option<oneshot::Receiver<()>>,
    completed: bool,
    immediate: bool,
}

impl Future for AcquirePermit {
    type Output = DecodePermit;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if self.immediate {
            self.immediate = false;
            return Poll::Ready(DecodePermit(self.sem.clone()));
        }
        let rx = self.rx.as_mut().expect("AcquirePermit polled after ready");
        match Pin::new(rx).poll(cx) {
            Poll::Ready(Ok(())) => {
                self.completed = true;
                self.rx = None;
                self.waiter_id = None;
                Poll::Ready(DecodePermit(self.sem.clone()))
            }
            Poll::Ready(Err(_)) => {
                // Should not happen while we hold `sem`; avoid leaking a permit.
                self.completed = true;
                self.rx = None;
                self.waiter_id = None;
                Poll::Ready(DecodePermit(self.sem.clone()))
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl Drop for AcquirePermit {
    fn drop(&mut self) {
        if self.completed {
            if self.immediate {
                // Immediate permit acquired synchronously but future dropped before poll.
                self.sem.release();
            }
            return;
        }
        let Some(id) = self.waiter_id.take() else {
            return;
        };
        // Hold the semaphore lock before `self.rx` drops so `release_locked`
        // cannot observe a half-dropped waiter and double-release a slot.
        let mut state = self.sem.state.lock().expect("decode semaphore poisoned");
        if let Some(pos) = state.waiters.iter().position(|(wid, _)| *wid == id) {
            state.waiters.remove(pos);
        } else {
            // `release_locked` already popped us and transferred a permit.
            DecodeSemaphore::release_locked(&mut state);
        }
    }
}

struct DecodePermit(Arc<DecodeSemaphore>);

impl Drop for DecodePermit {
    fn drop(&mut self) {
        self.0.release();
    }
}

fn image_decode_semaphore() -> &'static Arc<DecodeSemaphore> {
    static SEM: OnceLock<Arc<DecodeSemaphore>> = OnceLock::new();
    SEM.get_or_init(|| Arc::new(DecodeSemaphore::new(MAX_CONCURRENT_IMAGE_DECODES)))
}

/// Key uniquely identifying a local image file revision on disk.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct LocalImageKey {
    path: PathBuf,
    len: u64,
    modified_ns: u128,
}

impl LocalImageKey {
    fn from_path(path: PathBuf) -> Option<Self> {
        let meta = std::fs::metadata(&path).ok()?;
        let modified_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos());
        Some(Self {
            path,
            len: meta.len(),
            modified_ns,
        })
    }
}

struct TrackedLocalImage {
    refs: usize,
    render_image: Option<Weak<RenderImage>>,
}

static LOCAL_IMAGE_TRACKER: OnceLock<Mutex<HashMap<LocalImageKey, TrackedLocalImage>>> =
    OnceLock::new();

fn local_image_tracker() -> &'static Mutex<HashMap<LocalImageKey, TrackedLocalImage>> {
    LOCAL_IMAGE_TRACKER.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Tracks local preview images referenced by one document so hibernation and
/// tab close can evict both CPU decoded bitmaps and GPU atlas entries once no
/// other open document references the same file revision.
#[derive(Default)]
pub struct LocalImageSet {
    keys: Mutex<HashSet<LocalImageKey>>,
}

impl LocalImageSet {
    fn retain(&self, key: &LocalImageKey) {
        let inserted = self
            .keys
            .lock()
            .expect("local image set poisoned")
            .insert(key.clone());
        if !inserted {
            return;
        }
        let mut tracker = local_image_tracker()
            .lock()
            .expect("local image tracker poisoned");
        let entry = tracker.entry(key.clone()).or_insert(TrackedLocalImage {
            refs: 0,
            render_image: None,
        });
        entry.refs = entry.refs.saturating_add(1);
    }

    fn record_render_image(key: &LocalImageKey, rendered: &Arc<RenderImage>) {
        let mut tracker = local_image_tracker()
            .lock()
            .expect("local image tracker poisoned");
        if let Some(entry) = tracker.get_mut(key) {
            let same = entry
                .render_image
                .as_ref()
                .is_some_and(|weak| weak.as_ptr() == Arc::as_ptr(rendered));
            if !same {
                entry.render_image = Some(Arc::downgrade(rendered));
            }
        }
    }

    /// Release all local preview images tracked for this document, evicting
    /// assets whose global refcount reaches zero from both CPU and GPU caches.
    pub fn release(&self, mut window: Option<&mut Window>, cx: &mut App) {
        let drained: Vec<LocalImageKey> = self
            .keys
            .lock()
            .expect("local image set poisoned")
            .drain()
            .collect();
        if drained.is_empty() {
            return;
        }
        let drained_count = drained.len();
        let mut to_remove = Vec::new();
        {
            let mut tracker = local_image_tracker()
                .lock()
                .expect("local image tracker poisoned");
            for key in drained {
                if let Some(entry) = tracker.get_mut(&key) {
                    if entry.refs > 1 {
                        entry.refs -= 1;
                    } else if let Some(removed) = tracker.remove(&key) {
                        to_remove.push((key, removed.render_image));
                    }
                }
            }
        }
        let mut removed_count = 0usize;
        let mut atlas_dropped = 0usize;
        for (key, weak_render) in to_remove {
            cx.remove_asset::<DownscaledImageLoader>(&key);
            removed_count += 1;
            if let Some(rendered) = weak_render.and_then(|weak| weak.upgrade()) {
                cx.drop_image(rendered, window.as_deref_mut());
                atlas_dropped += 1;
            }
        }
        crate::typst_world::mem_log(format_args!(
            "[mem] local_images release: drained={drained_count} removed={removed_count} atlas_dropped={atlas_dropped}"
        ));
    }
}

/// Compute target dimensions fitting `(w, h)` within `max_edge` and
/// `max_pixels` while preserving aspect ratio (never upscales).
fn fit_within_limits(w: u32, h: u32, max_edge: u32, max_pixels: u64) -> (u32, u32) {
    if w == 0 || h == 0 {
        return (w, h);
    }
    let longest = w.max(h) as f64;
    let edge_scale = if longest > max_edge as f64 {
        max_edge as f64 / longest
    } else {
        1.0
    };
    let pixels = (w as f64) * (h as f64);
    let area_scale = if pixels > max_pixels as f64 {
        (max_pixels as f64 / pixels).sqrt()
    } else {
        1.0
    };
    let scale = edge_scale.min(area_scale);
    if scale >= 1.0 {
        return (w, h);
    }
    let tw = ((w as f64) * scale).floor().max(1.0) as u32;
    let th = ((h as f64) * scale).floor().max(1.0) as u32;
    (tw, th)
}

fn decode_downscaled_raster(
    bytes: &[u8],
    path: &Path,
) -> Result<Arc<RenderImage>, ImageCacheError> {
    let decoded = image::load_from_memory(bytes)
        .map_err(|err| ImageCacheError::Other(Arc::new(err.into())))?;
    let (w, h) = (decoded.width(), decoded.height());
    let (tw, th) = fit_within_limits(w, h, MAX_IMAGE_EDGE, MAX_IMAGE_PIXELS);
    let resized = if tw < w || th < h {
        decoded.resize_exact(tw, th, FilterType::Triangle)
    } else {
        decoded
    };
    let mut rgba = resized.into_rgba8();
    // GPUI expects BGRA pixel order inside `RenderImage`.
    for pixel in rgba.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    let bgra_bytes = rgba.len();
    crate::typst_world::mem_log(format_args!(
        "[mem] local_image load: {} ({w}x{h} -> {tw}x{th}, {} KiB)",
        path.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string()),
        bgra_bytes / 1024
    ));
    let frame = image::Frame::new(rgba);
    Ok(Arc::new(RenderImage::new(vec![frame])))
}

struct DownscaledImageLoader;

impl Asset for DownscaledImageLoader {
    type Source = LocalImageKey;
    type Output = Result<Arc<RenderImage>, ImageCacheError>;

    fn load(
        source: Self::Source,
        cx: &mut App,
    ) -> impl std::future::Future<Output = Self::Output> + Send + 'static {
        let svg_renderer = cx.svg_renderer();
        let executor = cx.background_executor().clone();
        async move {
            let permit = image_decode_semaphore().acquire().await;
            executor
                .spawn(async move {
                    let _permit = permit;
                    let bytes = std::fs::read(&source.path).map_err(|err| {
                        ImageCacheError::Asset(format!("{}: {err}", source.path.display()).into())
                    })?;
                    match sniff_format(&bytes) {
                        Some("svg") => Image::from_bytes(ImageFormat::Svg, bytes)
                            .to_image_data(svg_renderer)
                            .map_err(Into::into),
                        Some("gif") => Image::from_bytes(ImageFormat::Gif, bytes)
                            .to_image_data(svg_renderer)
                            .map_err(Into::into),
                        _ => decode_downscaled_raster(&bytes, &source.path),
                    }
                })
                .await
        }
    }
}

/// Resolve `url` for display, relative to `base_dir` when it is a local path.
/// Local raster images are decoded off the UI thread, downscaled to fit a
/// readable preview column, and tracked in `tracker` so hibernation and tab
/// close can release both CPU and GPU memory.
pub fn resolve_tracked(
    url: &SharedUri,
    base_dir: Option<&Path>,
    tracker: &Arc<LocalImageSet>,
) -> ImageSource {
    let raw = url.as_ref();
    if let Some(data) = raw.strip_prefix("data:") {
        return decode_data_url(data)
            .map(ImageSource::Image)
            .unwrap_or_else(|| url.clone().into());
    }
    match local_path(raw, base_dir) {
        Some(path) => {
            let Some(key) = LocalImageKey::from_path(path.clone()) else {
                return ImageSource::from(path);
            };
            let tracker = tracker.clone();
            ImageSource::Custom(Arc::new(move |window, cx| {
                tracker.retain(&key);
                let result = window.use_asset::<DownscaledImageLoader>(&key, cx)?;
                if let Ok(ref rendered) = result {
                    LocalImageSet::record_render_image(&key, rendered);
                }
                Some(result)
            }))
        }
        None => url.clone().into(),
    }
}

/// Resolve `url` for display without per-document tracking.
#[cfg(test)]
#[allow(dead_code)]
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

    #[test]
    fn fit_within_limits_preserves_aspect_and_caps_pixels() {
        assert_eq!(
            fit_within_limits(200, 100, MAX_IMAGE_EDGE, MAX_IMAGE_PIXELS),
            (200, 100)
        );
        assert_eq!(
            fit_within_limits(0, 100, MAX_IMAGE_EDGE, MAX_IMAGE_PIXELS),
            (0, 100)
        );
        for (w, h) in [(3034, 2618), (3171, 911), (3087, 1731)] {
            let (tw, th) = fit_within_limits(w, h, MAX_IMAGE_EDGE, MAX_IMAGE_PIXELS);
            assert!(
                tw <= MAX_IMAGE_EDGE && th <= MAX_IMAGE_EDGE,
                "{w}x{h} -> {tw}x{th}"
            );
            assert!(
                (tw as u64) * (th as u64) <= MAX_IMAGE_PIXELS,
                "{w}x{h} -> {tw}x{th}"
            );
            let orig_ratio = w as f64 / h as f64;
            let new_ratio = tw as f64 / th as f64;
            assert!(
                (orig_ratio - new_ratio).abs() < 0.02,
                "{w}x{h} -> {tw}x{th}"
            );
        }
    }

    #[test]
    fn decode_downscaled_raster_resizes_and_swaps_to_bgra() {
        let mut img = image::RgbaImage::new(2000, 1500);
        for pixel in img.pixels_mut() {
            *pixel = image::Rgba([255, 10, 20, 255]);
        }
        let mut png = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let rendered = decode_downscaled_raster(&png, Path::new("test.png")).unwrap();
        let bytes = rendered.as_bytes(0).expect("frame bytes");
        assert!(bytes.len() <= (MAX_IMAGE_PIXELS as usize) * 4);
        // RGBA [255, 10, 20, 255] must become BGRA [20, 10, 255, 255].
        assert_eq!(&bytes[0..4], &[20, 10, 255, 255]);
    }

    #[test]
    fn decode_semaphore_caps_concurrency_and_recovers_from_cancellations() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        futures::executor::block_on(async {
            let sem = Arc::new(DecodeSemaphore::new(2));

            // 1. Immediate permit dropped before first poll releases slot cleanly.
            {
                let _unpolled = sem.acquire();
            }
            assert_eq!(sem.state.lock().unwrap().in_flight, 0);

            // 2. Queued waiter cancelled before waking releases cleanly without deadlock.
            let p1 = sem.acquire().await;
            let p2 = sem.acquire().await;
            {
                let _queued_cancelled = sem.acquire();
            }
            assert_eq!(sem.state.lock().unwrap().waiters.len(), 0);
            assert_eq!(sem.state.lock().unwrap().in_flight, 2);

            // 3. Waiter woken by drop(p1) then dropped before polling transfers slot to p4.
            let woken_then_dropped = sem.acquire();
            let mut p4 = sem.acquire();
            drop(p1);
            drop(woken_then_dropped);
            let p4_permit = Pin::new(&mut p4).await;
            assert_eq!(sem.state.lock().unwrap().in_flight, 2);
            drop(p2);
            drop(p4_permit);
            assert_eq!(sem.state.lock().unwrap().in_flight, 0);

            // 4. Stress test max in-flight across 12 concurrent tasks.
            let active = Arc::new(AtomicUsize::new(0));
            let peak = Arc::new(AtomicUsize::new(0));
            let mut handles = Vec::new();
            for _ in 0..12 {
                let sem = sem.clone();
                let active = active.clone();
                let peak = peak.clone();
                handles.push(std::thread::spawn(move || {
                    futures::executor::block_on(async move {
                        let _permit = sem.acquire().await;
                        let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                        peak.fetch_max(now, Ordering::SeqCst);
                        std::thread::sleep(std::time::Duration::from_millis(5));
                        active.fetch_sub(1, Ordering::SeqCst);
                    });
                }));
            }
            for h in handles {
                h.join().unwrap();
            }
            assert!(peak.load(Ordering::SeqCst) <= 2);
            assert_eq!(sem.state.lock().unwrap().in_flight, 0);
            assert!(sem.state.lock().unwrap().waiters.is_empty());
        });
    }
}
