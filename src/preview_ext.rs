//! Preview extensions beyond CommonMark and GFM: GitHub alerts, math,
//! Mermaid diagrams and inline HTML (see `html_inline`).

use std::{
    collections::{HashMap, VecDeque, hash_map::DefaultHasher},
    hash::{Hash, Hasher},
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use gpui_kit::assets::IconName;
use gpui_kit::{
    AnyElement, App, FontWeight, HitboxBehavior, Hsla, Image, ImageFormat, InteractiveElement as _,
    IntoElement, MouseButton, MouseDownEvent, ObjectFit, ParentElement as _, Pixels, Rgba,
    ScrollDelta, ScrollEvent, ScrollHandle, SharedString, StatefulInteractiveElement as _,
    Styled as _, StyledImage as _, WeakEntity, Window,
    base::{InteractiveElementExt as _, TextViewState},
    canvas,
    component::{
        ActiveTheme as _, Icon, Sizable as _,
        button::Button,
        h_flex,
        scroll::{Scrollbar, ScrollbarMode},
        text::{
            InlineElement, InlineRenderContext, MarkdownExtensions, MarkdownNode,
            MarkdownParseContext, MarkdownPlugin, markdown_ast::Node,
        },
        v_flex,
    },
    div, img,
    prelude::FluentBuilder as _,
    px, rgb,
};

use crate::{
    actions::ViewDiagram,
    analysis::content_hash,
    diagram::{self, DiagramTheme},
    html_block::{HtmlBlockPlugin, PreviewEnv, nested_view},
    math::{self, MathStyle},
    settings::MathOverflow,
    themes::AppSettings,
};

/// Keeps the shared `OnceLock<MarkdownExtensions>` roots alive for the
/// lifetime of a document view while plugins hold only `Weak` references to
/// them, breaking self-referential `Arc` cycles.
pub struct ExtensionRoots(#[allow(dead_code)] Vec<Arc<OnceLock<MarkdownExtensions>>>);

#[cfg(test)]
impl ExtensionRoots {
    fn downgrade_all(&self) -> Vec<Weak<OnceLock<MarkdownExtensions>>> {
        self.0.iter().map(Arc::downgrade).collect()
    }
}

/// The parser configuration and plugins the preview renders with.
pub fn markdown_extensions(
    preview: &gpui_kit::Entity<TextViewState>,
    env: &Arc<PreviewEnv>,
    live: &Arc<crate::live::LiveState>,
) -> (MarkdownExtensions, MathCache, ExtensionRoots) {
    let cache = MathCache::new(preview);
    let diagrams = DiagramCache::new(preview);
    // The full set, for the content of `<details>` and aligned sections.
    let full = Arc::new(OnceLock::new());
    // Inline-only segment view for prose split around embedded `$$…$$` formulas;
    // `split_embedded: false` prevents any recursive re-splitting.
    let segment_extensions = Arc::new(OnceLock::new());
    let with_math = |extensions: MarkdownExtensions, split_embedded: bool| {
        extensions
            // These first, so they see every block before another plugin
            // claims it: one notes inline tags, the other hides the blocks
            // inside an HTML section.
            .block_parser(crate::html_inline::observe_block)
            .plugin(HtmlBlockPlugin::new(
                env.clone(),
                Arc::downgrade(&full),
                preview.downgrade(),
            ))
            .plugin(crate::html_inline::HtmlInlinePlugin)
            .plugin(BlockMathPlugin {
                cache: cache.clone(),
                env: env.clone(),
                body_extensions: Arc::downgrade(&segment_extensions),
                split_embedded,
            })
            .plugin(InlineMathPlugin {
                cache: cache.clone(),
            })
            .plugin(MermaidPlugin {
                cache: diagrams.clone(),
            })
    };
    _ = segment_extensions.set(with_math(MarkdownExtensions::default(), false));
    // Alert bodies are rendered by their own nested view, which needs math too.
    let alert = AlertPlugin {
        body_extensions: with_math(MarkdownExtensions::default(), true),
        env: env.clone(),
    };
    // Live Preview's editor goes in before anything else can claim the
    // blocks it's editing. A list item or line with nothing in it yet is
    // drawn by a view of its own, with a paragraph for the editor.
    let nested = Arc::new(OnceLock::new());
    let table = {
        let state = live.clone();
        let nested = Arc::downgrade(&nested);
        move || crate::live::TablePlugin::new(state.clone(), nested.clone())
    };
    let live = crate::live::LiveBlockPlugin::new(
        live.clone(),
        preview.downgrade(),
        Arc::downgrade(&nested),
        env.clone(),
    );
    let extensions = with_math(
        MarkdownExtensions::default()
            .frontmatter()
            .plugin(live)
            .plugin(table()),
        true,
    )
    .plugin(gpui_kit::component::text::FrontmatterPlugin::new())
    .plugin(alert);
    _ = full.set(extensions.clone());
    let placeholder = crate::live::PlaceholderPlugin::new(preview.downgrade());
    _ = nested.set(
        with_math(
            MarkdownExtensions::default()
                .frontmatter()
                .plugin(placeholder)
                .plugin(table()),
            true,
        )
        .plugin(gpui_kit::component::text::FrontmatterPlugin::new())
        .plugin(AlertPlugin {
            body_extensions: with_math(MarkdownExtensions::default(), true),
            env: env.clone(),
        }),
    );
    let roots = ExtensionRoots(vec![full, segment_extensions, nested]);
    (extensions, cache, roots)
}

// -------------------------------------------------------------------------
// GitHub alerts

/// The five GitHub alert types, e.g. `> [!NOTE]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlertKind {
    Note,
    Tip,
    Important,
    Warning,
    Caution,
}

impl AlertKind {
    fn from_marker(marker: &str) -> Option<Self> {
        let name = marker.strip_prefix("[!")?.strip_suffix(']')?;
        Some(match name.to_ascii_uppercase().as_str() {
            "NOTE" => Self::Note,
            "TIP" => Self::Tip,
            "IMPORTANT" => Self::Important,
            "WARNING" => Self::Warning,
            "CAUTION" => Self::Caution,
            _ => return None,
        })
    }

    pub(crate) fn title(self) -> &'static str {
        match self {
            Self::Note => "Note",
            Self::Tip => "Tip",
            Self::Important => "Important",
            Self::Warning => "Warning",
            Self::Caution => "Caution",
        }
    }

    pub(crate) fn icon(self) -> IconName {
        match self {
            Self::Note => IconName::Info,
            Self::Tip => IconName::Lightbulb,
            Self::Important => IconName::MessageSquareWarning,
            Self::Warning => IconName::TriangleAlert,
            Self::Caution => IconName::OctagonAlert,
        }
    }

    fn color(self, cx: &App) -> Hsla {
        let theme = cx.theme();
        match self {
            Self::Note => theme.info,
            Self::Tip => theme.success,
            Self::Important => theme.magenta,
            Self::Warning => theme.warning,
            Self::Caution => theme.danger,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
struct Alert {
    kind: AlertKind,
    /// The alert's Markdown content, without the quote markers.
    body: SharedString,
}

/// Split a blockquote's source into an alert, if its first line is an alert
/// marker and nothing else, as GitHub requires.
pub fn parse_alert(blockquote_source: &str) -> Option<(AlertKind, String)> {
    let mut lines = blockquote_source.lines().map(|line| {
        let line = line.trim_start();
        match line.strip_prefix('>') {
            Some(rest) => rest.strip_prefix(' ').unwrap_or(rest),
            // A lazy continuation line.
            None => line,
        }
    });
    let kind = AlertKind::from_marker(lines.next()?.trim())?;
    let body = lines.collect::<Vec<_>>().join("\n");
    Some((kind, body.trim().to_string()))
}

struct AlertPlugin {
    body_extensions: MarkdownExtensions,
    env: Arc<PreviewEnv>,
}

impl MarkdownPlugin for AlertPlugin {
    fn is_block(&self) -> bool {
        true
    }

    fn name(&self) -> &str {
        "github-alert"
    }

    fn parse(&self, node: &Node, cx: &MarkdownParseContext<'_>) -> Option<MarkdownNode> {
        let Node::Blockquote(_) = node else {
            return None;
        };
        let source = cx.node_source(node)?;
        let (kind, body) = parse_alert(source)?;
        Some(
            MarkdownNode::new(
                "github-alert",
                Alert {
                    kind,
                    body: body.clone().into(),
                },
            )
            .text(format!("{}\n{body}", kind.title()))
            .markdown(source),
        )
    }

    fn render(&self, node: &MarkdownNode, _: &mut Window, cx: &mut App) -> impl IntoElement {
        let alert = node.data::<Alert>().expect("alert node data");
        let color = alert.kind.color(cx);
        let id = SharedString::from(format!("alert-{}", content_hash(&alert.body)));

        v_flex()
            .w_full()
            .gap_1()
            .px_4()
            .py_3()
            .rounded(cx.theme().radius_lg)
            .border_1()
            .border_color(color.opacity(0.35))
            .bg(color.opacity(0.06))
            .child(
                h_flex()
                    .gap_2()
                    .text_color(color)
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(Icon::new(alert.kind.icon()).small())
                    .child(alert.kind.title()),
            )
            .when(!alert.body.is_empty(), |this| {
                this.child(nested_view(
                    id,
                    alert.body.clone(),
                    self.body_extensions.clone(),
                    &self.env,
                ))
            })
    }
}

// -------------------------------------------------------------------------
// Math

#[derive(Debug, Clone, PartialEq, Eq)]
struct Formula {
    tex: String,
    style: MathStyle,
}

pub(crate) fn inline_math_node_with_style(
    tex: &str,
    source: &str,
    style: MathStyle,
) -> MarkdownNode {
    // Always keep the plugin name `"inline-math"` so GPUI Base dispatches
    // inline rendering to `InlineMathPlugin` (not `BlockMathPlugin`, which is
    // block-only and falls back to raw source text when rendered inline).
    formula_node_named("inline-math", tex, style, source)
}

fn formula_node_named(name: &str, tex: &str, style: MathStyle, source: &str) -> MarkdownNode {
    MarkdownNode::new(
        name,
        Formula {
            tex: tex.to_string(),
            style,
        },
    )
    .text(tex.trim().to_string())
    .accessibility_label(format!("Formula: {}", tex.trim()))
    .markdown(source.to_string())
}

/// Coalesce bursts of completed background renders into one inline relayout.
const INVALIDATE_COALESCE_WINDOW: Duration = Duration::from_millis(16);

enum CacheEntry<T> {
    Pending,
    Ready { value: Arc<T>, bytes: usize },
    Failed(SharedString),
}

struct CacheSlot<T> {
    entry: CacheEntry<T>,
    last_used: u64,
}

fn hash_value<T: Hash>(value: &T) -> u64 {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

fn schedule_preview_invalidate(
    preview: &WeakEntity<TextViewState>,
    scheduled: &Arc<AtomicBool>,
    cx: &mut App,
) {
    if scheduled
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let flag = scheduled.clone();
    let preview = preview.clone();
    cx.spawn(async move |cx| {
        cx.background_executor()
            .timer(INVALIDATE_COALESCE_WINDOW)
            .await;
        flag.store(false, Ordering::Release);
        _ = preview.update(cx, |preview, cx| preview.invalidate_inline_layout(cx));
    })
    .detach();
}

/// Remove an evicted image from GPUI's asset cache when nothing else holds
/// either the prepared wrapper or the underlying `Arc<Image>`.
fn remove_unique_image_asset<T>(
    entry: Arc<T>,
    image_of: impl FnOnce(&T) -> &Arc<Image>,
    cx: &mut App,
) {
    if Arc::strong_count(&entry) != 1 {
        return;
    }
    let image = image_of(&entry);
    if Arc::strong_count(image) != 1 {
        return;
    }
    let image = image.clone();
    drop(entry);
    image.remove_asset(cx);
}

/// A rendered formula ready to paint.
struct PreparedMath {
    image: Arc<Image>,
    width: f32,
    height: f32,
    baseline: f32,
}

/// LaTeX source, style, font size (as bits) and RGBA color.
#[derive(Debug, Clone, PartialEq, Eq)]
struct MathKey {
    tex: String,
    style: MathStyle,
    font_size_bits: u32,
    rgba: u32,
}

impl MathKey {
    fn hash_parts(tex: &str, style: MathStyle, font_size_bits: u32, rgba: u32) -> u64 {
        let mut hasher = DefaultHasher::new();
        tex.hash(&mut hasher);
        style.hash(&mut hasher);
        font_size_bits.hash(&mut hasher);
        rgba.hash(&mut hasher);
        hasher.finish()
    }

    fn matches(&self, tex: &str, style: MathStyle, font_size_bits: u32, rgba: u32) -> bool {
        self.tex == tex
            && self.style == style
            && self.font_size_bits == font_size_bits
            && self.rgba == rgba
    }
}

/// Byte-budgeted LRU store keyed by `MathKey` with allocation-free borrowed
/// lookup via hash buckets and exact equality checks.
struct MathLru<T> {
    buckets: HashMap<u64, Vec<(MathKey, CacheSlot<T>)>>,
    total_entries: usize,
    total_bytes: usize,
    clock: u64,
    max_entries: usize,
    max_bytes: usize,
}

impl<T> MathLru<T> {
    fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            buckets: HashMap::new(),
            total_entries: 0,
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

    fn get(
        &mut self,
        tex: &str,
        style: MathStyle,
        font_size_bits: u32,
        rgba: u32,
    ) -> Option<&CacheEntry<T>> {
        let hash = MathKey::hash_parts(tex, style, font_size_bits, rgba);
        let next_tick = self.clock + 1;
        let bucket = self.buckets.get_mut(&hash)?;
        let (_, slot) = bucket
            .iter_mut()
            .find(|(key, _)| key.matches(tex, style, font_size_bits, rgba))?;
        self.clock = next_tick;
        slot.last_used = next_tick;
        Some(&slot.entry)
    }

    fn insert_pending(&mut self, key: MathKey) -> Vec<Arc<T>> {
        let hash = MathKey::hash_parts(&key.tex, key.style, key.font_size_bits, key.rgba);
        let evicted = self.evict(self.max_entries.saturating_sub(1), None, None);
        let tick = self.next_tick();
        let bucket = self.buckets.entry(hash).or_default();
        if let Some((_, slot)) = bucket.iter_mut().find(|(existing, _)| existing == &key) {
            if let CacheEntry::Ready { bytes, .. } = slot.entry {
                self.total_bytes = self.total_bytes.saturating_sub(bytes);
            }
            slot.entry = CacheEntry::Pending;
            slot.last_used = tick;
        } else {
            bucket.push((
                key,
                CacheSlot {
                    entry: CacheEntry::Pending,
                    last_used: tick,
                },
            ));
            self.total_entries += 1;
        }
        evicted
    }

    fn complete(&mut self, key: &MathKey, entry: CacheEntry<T>) -> Vec<Arc<T>> {
        let hash = MathKey::hash_parts(&key.tex, key.style, key.font_size_bits, key.rgba);
        let new_bytes = match &entry {
            CacheEntry::Ready { bytes, .. } => *bytes,
            CacheEntry::Pending | CacheEntry::Failed(_) => 0,
        };
        let tick = self.next_tick();
        let bucket = self.buckets.entry(hash).or_default();
        if let Some((_, slot)) = bucket.iter_mut().find(|(existing, _)| existing == key) {
            if let CacheEntry::Ready { bytes, .. } = slot.entry {
                self.total_bytes = self.total_bytes.saturating_sub(bytes);
            }
            slot.entry = entry;
            slot.last_used = tick;
        } else {
            bucket.push((
                key.clone(),
                CacheSlot {
                    entry,
                    last_used: tick,
                },
            ));
            self.total_entries += 1;
        }
        self.total_bytes += new_bytes;
        self.evict(self.max_entries, Some(self.max_bytes), Some((hash, key)))
    }

    fn drain_ready(&mut self) -> Vec<Arc<T>> {
        let mut drained = Vec::new();
        for (_, bucket) in self.buckets.drain() {
            for (_, slot) in bucket {
                if let CacheEntry::Ready { value, .. } = slot.entry {
                    drained.push(value);
                }
            }
        }
        self.total_entries = 0;
        self.total_bytes = 0;
        drained
    }

    fn evict(
        &mut self,
        max_entries: usize,
        max_bytes: Option<usize>,
        keep: Option<(u64, &MathKey)>,
    ) -> Vec<Arc<T>> {
        let mut evicted = Vec::new();
        while self.total_entries > max_entries
            || max_bytes.is_some_and(|limit| self.total_bytes > limit)
        {
            let mut victim: Option<(u64, usize, u64)> = None;
            for (&hash, bucket) in &self.buckets {
                for (ix, (k, slot)) in bucket.iter().enumerate() {
                    if matches!(slot.entry, CacheEntry::Pending) {
                        continue;
                    }
                    if keep.is_some_and(|(kh, kk)| hash == kh && k == kk) {
                        continue;
                    }
                    if victim.is_none_or(|(_, _, best)| slot.last_used < best) {
                        victim = Some((hash, ix, slot.last_used));
                    }
                }
            }
            let Some((hash, ix, _)) = victim else {
                break;
            };
            let remove_bucket = {
                let bucket = self
                    .buckets
                    .get_mut(&hash)
                    .expect("eviction bucket must exist");
                let (_, slot) = bucket.swap_remove(ix);
                self.total_entries = self.total_entries.saturating_sub(1);
                if let CacheEntry::Ready { value, bytes } = slot.entry {
                    self.total_bytes = self.total_bytes.saturating_sub(bytes);
                    evicted.push(value);
                }
                bucket.is_empty()
            };
            if remove_bucket {
                self.buckets.remove(&hash);
            }
        }
        evicted
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.total_entries
    }

    #[cfg(test)]
    fn bytes(&self) -> usize {
        self.total_bytes
    }
}

struct MathCacheState {
    lru: MathLru<PreparedMath>,
    in_flight: usize,
    queue: VecDeque<MathKey>,
}

/// Formulas rendered for the preview, keyed by source, style, size and
/// color. Rendering runs on a background thread with bounded concurrency; the
/// preview is asked to lay out again once a batch of formulas is ready.
#[derive(Clone)]
pub(crate) struct MathCache {
    state: Arc<Mutex<MathCacheState>>,
    preview: WeakEntity<TextViewState>,
    invalidate_scheduled: Arc<AtomicBool>,
}

/// Computer Modern has a smaller x-height than interface sans-serif fonts;
/// scale formulas so they read at the same size as the text around them.
pub(crate) const INLINE_MATH_SCALE: f32 = 1.15;
/// Display formulas are set a little larger again, as in print.
pub(crate) const DISPLAY_MATH_SCALE: f32 = 1.3;

/// Max cached formulas and encoded SVG byte budget before LRU eviction.
const MATH_CACHE_LIMIT: usize = 512;
const MATH_CACHE_MAX_BYTES: usize = 16 * 1024 * 1024;
/// Maximum concurrent background formula renders.
const MATH_MAX_CONCURRENT: usize = 4;

enum Lookup {
    Ready(Arc<PreparedMath>),
    Waiting,
    Failed(SharedString),
}

impl MathCache {
    fn new(preview: &gpui_kit::Entity<TextViewState>) -> Self {
        Self {
            state: Arc::new(Mutex::new(MathCacheState {
                lru: MathLru::new(MATH_CACHE_LIMIT, MATH_CACHE_MAX_BYTES),
                in_flight: 0,
                queue: VecDeque::new(),
            })),
            preview: preview.downgrade(),
            invalidate_scheduled: Arc::new(AtomicBool::new(false)),
        }
    }

    /// The prepared formula, starting or queueing its rendering when it is new.
    fn get(&self, formula: &Formula, font_size: f32, color: Hsla, cx: &mut App) -> Lookup {
        let rgba = u32::from(Rgba::from(color));
        let font_size_bits = font_size.to_bits();
        let (job, evicted) = {
            let mut state = self.state.lock().expect("math cache poisoned");
            match state
                .lru
                .get(&formula.tex, formula.style, font_size_bits, rgba)
            {
                Some(CacheEntry::Ready { value, .. }) => return Lookup::Ready(value.clone()),
                Some(CacheEntry::Pending) => return Lookup::Waiting,
                Some(CacheEntry::Failed(error)) => return Lookup::Failed(error.clone()),
                None => {}
            }
            let key = MathKey {
                tex: formula.tex.clone(),
                style: formula.style,
                font_size_bits,
                rgba,
            };
            let evicted = state.lru.insert_pending(key.clone());
            let job = if state.in_flight < MATH_MAX_CONCURRENT {
                state.in_flight += 1;
                Some(key)
            } else {
                state.queue.push_back(key);
                None
            };
            (job, evicted)
        };
        for math in evicted {
            remove_unique_image_asset(math, |math| &math.image, cx);
        }
        if let Some(job) = job {
            self.spawn_render(job, cx);
        }
        Lookup::Waiting
    }

    fn spawn_render(&self, key: MathKey, cx: &mut App) {
        let color = format!("#{:08x}", key.rgba);
        let font_size = f32::from_bits(key.font_size_bits);
        let tex = key.tex.clone();
        let style = key.style;
        let task = cx
            .background_executor()
            .spawn(async move { math::render(&tex, style, font_size, &color) });
        let cache = self.clone();
        cx.spawn(async move |cx| {
            let entry = match task.await {
                Ok(svg) => {
                    // Layout snaps sizes to whole pixels; round up so the
                    // formula is never clipped and its baseline, which sits
                    // at the very bottom of formulas without descenders,
                    // stays inside the box the inline layout validates.
                    let height = svg.height.ceil();
                    let svg_bytes = svg.svg.into_bytes();
                    let bytes = svg_bytes.len();
                    CacheEntry::Ready {
                        value: Arc::new(PreparedMath {
                            image: Arc::new(Image::from_bytes(ImageFormat::Svg, svg_bytes)),
                            width: svg.width.ceil(),
                            height,
                            baseline: svg.baseline.clamp(0., height),
                        }),
                        bytes,
                    }
                }
                Err(error) => CacheEntry::Failed(error.into()),
            };
            let preview_alive = cache.preview.upgrade().is_some();
            let (evicted, next) = {
                let mut state = cache.state.lock().expect("math cache poisoned");
                if preview_alive {
                    let evicted = state.lru.complete(&key, entry);
                    let next = state.queue.pop_front();
                    if next.is_none() {
                        state.in_flight = state.in_flight.saturating_sub(1);
                    }
                    (evicted, next)
                } else {
                    state.queue.clear();
                    state.in_flight = state.in_flight.saturating_sub(1);
                    (state.lru.drain_ready(), None)
                }
            };
            cx.update(|cx| {
                for math in evicted {
                    remove_unique_image_asset(math, |math| &math.image, cx);
                }
                if preview_alive {
                    if let Some(next) = next {
                        cache.spawn_render(next, cx);
                    }
                    schedule_preview_invalidate(&cache.preview, &cache.invalidate_scheduled, cx);
                }
            });
        })
        .detach();
    }
}

fn math_image_sized(math: &PreparedMath, width: f32, height: f32) -> gpui_kit::Img {
    img(math.image.clone())
        .object_fit(ObjectFit::Contain)
        .flex_shrink_0()
        .w(px(width))
        .h(px(height))
}

/// Scale a rendered formula down proportionally when it exceeds `max_width`,
/// never shrinking below `min_scale` so ultra-wide equations remain readable
/// (falling back to horizontal scrolling in block mode).
pub(crate) fn fit_math_size(
    width: f32,
    height: f32,
    baseline: f32,
    max_width: f32,
    min_scale: f32,
) -> (f32, f32, f32) {
    if max_width <= 0. || width <= max_width || width <= 0. {
        return (width, height, baseline);
    }
    let scale = (max_width / width).clamp(min_scale, 1.);
    let h = (height * scale).ceil().max(1.);
    (
        (width * scale).ceil().max(1.),
        h,
        (baseline * scale).clamp(0., h),
    )
}

/// Choose the rendered size and whether a horizontal scrollbar is needed
/// for a wide display formula under `mode`.
pub(crate) fn math_dimensions(
    width: f32,
    height: f32,
    baseline: f32,
    max_width: f32,
    min_scale: f32,
    mode: MathOverflow,
) -> (f32, f32, bool) {
    match mode {
        MathOverflow::Scale => {
            let (w, h, _) = fit_math_size(width, height, baseline, max_width, min_scale);
            (w, h, w > max_width)
        }
        MathOverflow::Scroll => (width, height, max_width > 0. && width > max_width),
    }
}

/// How long a plain mouse wheel stays guarded after hitting the left or right
/// edge of a wide formula, absorbing overshoot notches before scrolling the
/// document vertically.
const MATH_EDGE_HOLD: Duration = Duration::from_millis(300);

static SCROLLBAR_CLICKED: AtomicBool = AtomicBool::new(false);

/// Return whether a press landed on a formula's horizontal scrollbar strip
/// since the last check, clearing the flag so Live Preview won't treat a short
/// thumb/track click as entering edit mode.
pub(crate) fn take_scrollbar_clicked() -> bool {
    SCROLLBAR_CLICKED.swap(false, Ordering::Relaxed)
}

pub(crate) fn is_scrollbar_clicked() -> bool {
    SCROLLBAR_CLICKED.load(Ordering::Relaxed)
}

pub(crate) fn clear_scrollbar_clicked() {
    SCROLLBAR_CLICKED.store(false, Ordering::Relaxed);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WheelAction {
    ScrollTo(Pixels),
    Absorb,
    PassThrough,
}

#[derive(Default)]
struct MathWheelGuard {
    /// Direction (`-1` = toward left/start, `+1` = toward right/end) and expiry
    /// of the edge hold armed when a real horizontal scroll lands on an edge.
    /// Absorbed ticks never extend the deadline.
    edge_hold: Option<(i8, Instant)>,
}

impl MathWheelGuard {
    fn handle(
        &mut self,
        current: Pixels,
        max: Pixels,
        delta_y: Pixels,
        now: Instant,
    ) -> WheelAction {
        if max <= px(0.) {
            self.edge_hold = None;
            return WheelAction::PassThrough;
        }
        let clamped = current.clamp(-max, px(0.));
        let next = (clamped + delta_y).clamp(-max, px(0.));
        let dir = if delta_y < px(0.) { 1i8 } else { -1i8 };
        if next != clamped {
            if next <= -max || next >= px(0.) {
                self.edge_hold = Some((dir, now + MATH_EDGE_HOLD));
            } else {
                self.edge_hold = None;
            }
            return WheelAction::ScrollTo(next);
        }
        if self
            .edge_hold
            .is_some_and(|(hold_dir, until)| hold_dir == dir && now < until)
        {
            return WheelAction::Absorb;
        }
        if self
            .edge_hold
            .is_some_and(|(hold_dir, until)| hold_dir == dir && now >= until)
        {
            self.edge_hold = None;
        }
        WheelAction::PassThrough
    }
}

/// Render a formula image centered when it fits, or left-aligned inside a
/// horizontally scrollable box with a persistent scrollbar right below it.
fn render_math_overflow_box(
    id: SharedString,
    math: &PreparedMath,
    max_width: f32,
    min_scale: f32,
    mode: MathOverflow,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let (w, h, overflow) = math_dimensions(
        math.width,
        math.height,
        math.baseline,
        max_width,
        min_scale,
        mode,
    );
    if !overflow {
        return div()
            .flex()
            .justify_center()
            .w_full()
            .child(math_image_sized(math, w, h))
            .into_any_element();
    }
    let scroll_id = SharedString::from(format!("{id}-scroll"));
    let scroll_handle = window
        .use_keyed_state(scroll_id.clone(), cx, |_, _| ScrollHandle::default())
        .read(cx)
        .clone();
    let guard_state = window.use_keyed_state(
        SharedString::from(format!("{id}-wheel-guard")),
        cx,
        |_, _| MathWheelGuard::default(),
    );
    let wheel_handle = scroll_handle.clone();
    let wheel_overlay = canvas(
        |bounds, window, _| window.insert_hitbox(bounds, HitboxBehavior::Normal),
        move |_, hitbox, window, _| {
            let view_id = window.current_view();
            let line_height = window.line_height();
            let hitbox_id = hitbox.id;
            let scroll_handle = wheel_handle.clone();
            let guard_state = guard_state.clone();
            window.on_mouse_event(move |event: &ScrollEvent, phase, window, cx| {
                if !phase.capture() || !hitbox_id.should_handle_scroll(window) {
                    return;
                }
                let ScrollDelta::Lines(lines) = event.delta else {
                    return;
                };
                if lines.x != 0. || lines.y == 0. || !lines.y.is_finite() {
                    return;
                }
                let delta_y = event.delta.pixel_delta(line_height).y;
                let max = scroll_handle.max_offset().x.max(px(0.));
                let current = scroll_handle.offset().x;
                let action = guard_state.update(cx, |guard, _| {
                    guard.handle(current, max, delta_y, Instant::now())
                });
                match action {
                    WheelAction::ScrollTo(next) => {
                        let mut offset = scroll_handle.offset();
                        offset.x = next;
                        scroll_handle.set_offset(offset);
                        cx.notify(view_id);
                        cx.stop_propagation();
                    }
                    WheelAction::Absorb => {
                        cx.stop_propagation();
                    }
                    WheelAction::PassThrough => {}
                }
            });
        },
    )
    .absolute()
    .inset_0();
    let scrollbar_guard = canvas(
        |bounds, window, _| window.insert_hitbox(bounds, HitboxBehavior::Normal),
        move |_, hitbox, window, _| {
            let hitbox_id = hitbox.id;
            window.on_mouse_event(move |event: &MouseDownEvent, phase, window, _| {
                if phase.capture()
                    && event.button == MouseButton::Left
                    && hitbox_id.is_hovered(window)
                {
                    SCROLLBAR_CLICKED.store(true, Ordering::Relaxed);
                }
            });
        },
    )
    .absolute()
    .inset_0();
    v_flex()
        .relative()
        .w_full()
        .gap_1()
        .child(
            // Left-aligned when scrolling horizontally so the left edge
            // of a wide equation is never clipped by flexbox centering.
            div()
                .id(scroll_id)
                .w_full()
                .overflow_x_scroll()
                .lock_scroll_axis()
                .track_scroll(&scroll_handle)
                .child(
                    div()
                        .flex_none()
                        .w(px(w))
                        .child(math_image_sized(math, w, h)),
                ),
        )
        .child(
            // Keep the scrollbar in its own strip below the formula and bind
            // its viewport to this strip so it never overlays subscripts or
            // underbraces.
            div()
                .relative()
                .w_full()
                .h(px(18.))
                .child(scrollbar_guard)
                .child(
                    Scrollbar::horizontal(&scroll_handle)
                        .id(SharedString::from(format!("{id}-sb")))
                        .mode(ScrollbarMode::Always)
                        .viewport_from_layout(),
                ),
        )
        .child(wheel_overlay)
        .into_any_element()
}

/// Floating rendered formula preview shown beneath an expanded formula while
/// editing it in Live Preview (styled like Typora's math preview popover).
pub(crate) fn render_math_preview_popover(
    instance_key: usize,
    tex: &str,
    style: MathStyle,
    cache: &MathCache,
    font_size: f32,
    max_width: f32,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let formula = Formula {
        tex: tex.to_string(),
        style,
    };
    let scale = match style {
        MathStyle::Display => DISPLAY_MATH_SCALE,
        MathStyle::Inline => INLINE_MATH_SCALE,
    };
    let render_size = (font_size * scale).round().max(12.);
    let mode = AppSettings::get(cx).math_overflow;
    let dark = cx.theme().mode.is_dark();
    let (bg, border, text_color) = if dark {
        (
            Hsla::from(rgb(0x27272a)),
            Hsla::from(rgb(0x3f3f46)),
            Hsla::from(rgb(0xf4f4f5)),
        )
    } else {
        (
            Hsla::from(rgb(0x18181b)),
            Hsla::from(rgb(0x27272a)),
            Hsla::from(rgb(0xffffff)),
        )
    };
    let content_max_w = (max_width - 32.).max(160.);
    let body = match cache.get(&formula, render_size, text_color, cx) {
        Lookup::Ready(math) => {
            let (w, h, overflow) = math_dimensions(
                math.width,
                math.height,
                math.baseline,
                content_max_w,
                0.55,
                mode,
            );
            if !overflow {
                math_image_sized(&math, w, h).into_any_element()
            } else {
                div()
                    .w(px(content_max_w))
                    .child(render_math_overflow_box(
                        SharedString::from(format!(
                            "math-popover-{instance_key}-{}",
                            content_hash(tex)
                        )),
                        &math,
                        content_max_w,
                        0.55,
                        mode,
                        window,
                        cx,
                    ))
                    .into_any_element()
            }
        }
        Lookup::Waiting => div()
            .text_xs()
            .text_color(text_color.opacity(0.65))
            .child("…")
            .into_any_element(),
        Lookup::Failed(error) => div()
            .max_w(px(content_max_w))
            .text_xs()
            .text_color(Hsla::from(rgb(0xfca5a5)))
            .child(error)
            .into_any_element(),
    };
    v_flex()
        .items_center()
        .child(
            // Small upward pointer caret at the top edge of the preview box.
            gpui_kit::canvas(
                |_, _, _| {},
                move |bounds, _, window, _| {
                    let mut path = gpui_kit::PathBuilder::fill();
                    let mid_x = bounds.center().x;
                    path.move_to(gpui_kit::point(mid_x, bounds.top()));
                    path.line_to(gpui_kit::point(bounds.right(), bounds.bottom()));
                    path.line_to(gpui_kit::point(bounds.left(), bounds.bottom()));
                    path.close();
                    if let Ok(path) = path.build() {
                        window.paint_path(path, bg);
                    }
                },
            )
            .w(px(12.))
            .h(px(6.))
            .mb(px(-1.)),
        )
        .child(
            div()
                .px_4()
                .py_2p5()
                .rounded_md()
                .bg(bg)
                .border_1()
                .border_color(border)
                .shadow_lg()
                .child(body),
        )
        .into_any_element()
}

/// The formula's source, shown while it renders or when it cannot.
fn math_source(tex: &str, color: Hsla, cx: &App) -> gpui_kit::Div {
    div()
        .font_family(cx.theme().mono_font_family.clone())
        .text_color(color)
        .child(tex.trim().to_string())
}

/// Whether `source` uses display-math double-dollar delimiters (`$$…$$`).
pub(crate) fn is_double_dollar(source: &str) -> bool {
    let trimmed = source.trim();
    trimmed.len() >= 4 && trimmed.starts_with("$$") && trimmed.ends_with("$$")
}

/// A segment of a paragraph that contains one or more embedded `$$…$$`
/// display formulas so each display formula renders on its own line.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ParagraphPart {
    Markdown(String),
    DisplayMath(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum MathBlockData {
    Single(Formula),
    Segments { key: u64, parts: Vec<ParagraphPart> },
}

/// Split a paragraph containing embedded `$$…$$` `InlineMath` nodes into
/// alternating prose segments and standalone display formulas. Returns `None`
/// when the paragraph has no embedded double-dollar formulas.
fn split_embedded_display_math(
    paragraph: &markdown::mdast::Paragraph,
    source: &str,
    full_source: &str,
) -> Option<Vec<ParagraphPart>> {
    let base = paragraph.position.as_ref()?.start.offset;
    let indent = paragraph.position.as_ref()?.start.column.saturating_sub(1);
    let in_quote = crate::live::line_prefix(full_source, base).contains('>');
    let clean_text = |raw: &str| {
        let dedented = crate::live::clean_companion_markdown(raw, indent, in_quote);
        dedented.trim().to_string()
    };

    let mut parts = Vec::new();
    let mut cursor = 0usize;
    let mut found = false;

    for child in &paragraph.children {
        let Node::InlineMath(math) = child else {
            continue;
        };
        let Some(pos) = math.position.as_ref() else {
            continue;
        };
        let (Some(start), Some(end)) = (
            pos.start.offset.checked_sub(base),
            pos.end.offset.checked_sub(base),
        ) else {
            continue;
        };
        let Some(raw) = source.get(start..end) else {
            continue;
        };
        if !is_double_dollar(raw) {
            continue;
        }
        let tex = math.value.trim();
        if tex.is_empty() {
            continue;
        }
        found = true;
        if let Some(before) = source.get(cursor..start) {
            let text = clean_text(before);
            if !text.is_empty() {
                parts.push(ParagraphPart::Markdown(text));
            }
        }
        parts.push(ParagraphPart::DisplayMath(tex.to_string()));
        cursor = end;
    }

    if !found {
        return None;
    }
    if let Some(after) = source.get(cursor..) {
        let text = clean_text(after);
        if !text.is_empty() {
            parts.push(ParagraphPart::Markdown(text));
        }
    }
    Some(parts)
}

/// Display math: `$$` fences, a paragraph that is only `$$ … $$`, or a
/// paragraph containing embedded `$$ … $$` formulas (split onto their own
/// centered display lines).
struct BlockMathPlugin {
    cache: MathCache,
    env: Arc<PreviewEnv>,
    body_extensions: Weak<OnceLock<MarkdownExtensions>>,
    split_embedded: bool,
}

pub(crate) fn display_math_source(source: &str) -> Option<&str> {
    let body = source.trim().strip_prefix("$$")?.strip_suffix("$$")?.trim();
    (!body.is_empty()).then_some(body)
}

fn render_display_math_block(
    id: SharedString,
    formula: &Formula,
    cache: &MathCache,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let font_size = f32::from(window.text_style().font_size.to_pixels(window.rem_size()));
    let font_size = (font_size * DISPLAY_MATH_SCALE).round();
    let foreground = cx.theme().foreground;
    let mode = AppSettings::get(cx).math_overflow;
    let max_width = (crate::html_inline::column_width() - 8.).max(120.);

    let content = match cache.get(formula, font_size, foreground, cx) {
        Lookup::Ready(math) => {
            render_math_overflow_box(id, &math, max_width, 0.6, mode, window, cx)
        }
        Lookup::Waiting => div()
            .flex()
            .justify_center()
            .w_full()
            .child(math_source(&formula.tex, cx.theme().muted_foreground, cx))
            .into_any_element(),
        Lookup::Failed(error) => v_flex()
            .items_center()
            .gap_1()
            .w_full()
            .child(math_source(&formula.tex, cx.theme().danger, cx))
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(error),
            )
            .into_any_element(),
    };

    div().w_full().py_2().child(content).into_any_element()
}

impl MarkdownPlugin for BlockMathPlugin {
    fn is_block(&self) -> bool {
        true
    }

    fn name(&self) -> &str {
        "math"
    }

    fn parse(&self, node: &Node, cx: &MarkdownParseContext<'_>) -> Option<MarkdownNode> {
        match node {
            Node::Math(math) => {
                let source = cx.node_source(node).unwrap_or(&math.value);
                Some(
                    MarkdownNode::new(
                        "math",
                        MathBlockData::Single(Formula {
                            tex: math.value.clone(),
                            style: MathStyle::Display,
                        }),
                    )
                    .text(math.value.trim().to_string())
                    .accessibility_label(format!("Formula: {}", math.value.trim()))
                    .markdown(source.to_string()),
                )
            }
            Node::Paragraph(paragraph) => {
                let source = cx.node_source(node)?;
                if let Some(tex) = display_math_source(source) {
                    return Some(
                        MarkdownNode::new(
                            "math",
                            MathBlockData::Single(Formula {
                                tex: tex.to_string(),
                                style: MathStyle::Display,
                            }),
                        )
                        .text(tex.trim().to_string())
                        .accessibility_label(format!("Formula: {}", tex.trim()))
                        .markdown(source.to_string()),
                    );
                }
                if !self.split_embedded {
                    return None;
                }
                let parts = split_embedded_display_math(paragraph, source, cx.source())?;
                Some(
                    MarkdownNode::new(
                        "math",
                        MathBlockData::Segments {
                            key: content_hash(source),
                            parts,
                        },
                    )
                    .text(source.trim().to_string())
                    .markdown(source.to_string()),
                )
            }
            _ => None,
        }
    }

    fn render(&self, node: &MarkdownNode, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let start = node.source_range().map_or(0, |range| range.start);
        match node.data::<MathBlockData>().expect("math node data") {
            MathBlockData::Single(formula) => render_display_math_block(
                SharedString::from(format!("math-{start}-{}", content_hash(&formula.tex))),
                formula,
                &self.cache,
                window,
                cx,
            ),
            MathBlockData::Segments { key, parts } => {
                let mut stack = v_flex().w_full().gap_1();
                let extensions = self
                    .body_extensions
                    .upgrade()
                    .and_then(|lock| lock.get().cloned());
                for (ix, part) in parts.iter().enumerate() {
                    match part {
                        ParagraphPart::Markdown(md) => {
                            if let Some(extensions) = &extensions {
                                stack = stack.child(
                                    nested_view(
                                        SharedString::from(format!("math-seg-{start}-{key}-{ix}")),
                                        md.clone().into(),
                                        extensions.clone(),
                                        &self.env,
                                    )
                                    .selectable(false),
                                );
                            } else {
                                stack = stack.child(div().w_full().child(md.clone()));
                            }
                        }
                        ParagraphPart::DisplayMath(tex) => {
                            let formula = Formula {
                                tex: tex.clone(),
                                style: MathStyle::Display,
                            };
                            stack = stack.child(render_display_math_block(
                                SharedString::from(format!(
                                    "math-seg-{start}-{key}-{ix}-{}",
                                    content_hash(tex)
                                )),
                                &formula,
                                &self.cache,
                                window,
                                cx,
                            ));
                        }
                    }
                }
                stack.into_any_element()
            }
        }
    }
}

/// Inline math: `$…$`.
struct InlineMathPlugin {
    cache: MathCache,
}

/// Whether an inline `$…$` span is math. Like GitHub, prose such as
/// "costs $5 and $10" is not: the content may not start or end with
/// whitespace, and the closing dollar may not be followed by a digit.
pub(crate) fn is_inline_math(value: &str, following: Option<char>) -> bool {
    !value.is_empty()
        && !value.starts_with(char::is_whitespace)
        && !value.ends_with(char::is_whitespace)
        && !following.is_some_and(|ch| ch.is_ascii_digit())
}

impl MarkdownPlugin for InlineMathPlugin {
    fn name(&self) -> &str {
        "inline-math"
    }

    fn parse(&self, node: &Node, cx: &MarkdownParseContext<'_>) -> Option<MarkdownNode> {
        let Node::InlineMath(math) = node else {
            return None;
        };
        let end = node.position()?.end.offset;
        let source = cx.node_source(node).unwrap_or(&math.value);
        let display = is_double_dollar(source);
        let following = cx.source().get(end..).and_then(|rest| rest.chars().next());
        if !display && !is_inline_math(&math.value, following) {
            return None;
        }
        let style = if display {
            MathStyle::Display
        } else {
            MathStyle::Inline
        };
        Some(inline_math_node_with_style(&math.value, source, style))
    }

    fn render_inline(
        &self,
        node: &MarkdownNode,
        context: &InlineRenderContext,
        _: &mut Window,
        cx: &mut App,
    ) -> Option<InlineElement> {
        let formula = node.data::<Formula>()?;
        let scale = match formula.style {
            MathStyle::Display => DISPLAY_MATH_SCALE,
            MathStyle::Inline => INLINE_MATH_SCALE,
        };
        let font_size = (f32::from(context.font_size()) * scale).round();
        let color = context.text_style().color;
        let lookup = self.cache.get(formula, font_size, color, cx);
        match lookup {
            Lookup::Ready(math) => {
                // Keep long inline/embedded display formulas within the reading
                // column so neither edge is clipped.
                let max_width = (crate::html_inline::column_width() - 16.).max(120.);
                let (w, h, baseline) =
                    fit_math_size(math.width, math.height, math.baseline, max_width, 0.45);
                Some(InlineElement::new(math_image_sized(&math, w, h)).with_baseline(px(baseline)))
            }
            // The preview shows the node's text until the formula is ready.
            Lookup::Waiting | Lookup::Failed(_) => None,
        }
    }
}

// -------------------------------------------------------------------------
// Mermaid diagrams

#[derive(Debug, Clone, PartialEq, Eq)]
struct MermaidSource(String);

/// A rendered diagram ready to paint.
struct PreparedDiagram {
    image: Arc<Image>,
    width: f32,
    height: f32,
}

enum DiagramLookup {
    Ready(Arc<PreparedDiagram>),
    Waiting,
    Failed(SharedString),
}

/// Max cached diagrams and encoded SVG byte budget before LRU eviction.
const DIAGRAM_CACHE_LIMIT: usize = 128;
const DIAGRAM_CACHE_MAX_BYTES: usize = 32 * 1024 * 1024;
/// Maximum concurrent background Mermaid diagram renders.
const DIAGRAM_MAX_CONCURRENT: usize = 2;
/// Diagrams are laid out for this text size and scaled with the preview's.
const DIAGRAM_FONT_SIZE: f32 = 16.;

/// Byte-budgeted LRU store keyed by `(source_hash, theme_hash)`.
struct DiagramLru<T> {
    entries: HashMap<(u64, u64), CacheSlot<T>>,
    total_bytes: usize,
    clock: u64,
    max_entries: usize,
    max_bytes: usize,
}

impl<T> DiagramLru<T> {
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

    fn get(&mut self, key: &(u64, u64)) -> Option<&CacheEntry<T>> {
        let next_tick = self.clock + 1;
        let slot = self.entries.get_mut(key)?;
        self.clock = next_tick;
        slot.last_used = next_tick;
        Some(&slot.entry)
    }

    fn insert_pending(&mut self, key: (u64, u64)) -> Vec<Arc<T>> {
        let evicted = self.evict(self.max_entries.saturating_sub(1), None, None);
        let tick = self.next_tick();
        if let Some(old) = self.entries.insert(
            key,
            CacheSlot {
                entry: CacheEntry::Pending,
                last_used: tick,
            },
        ) && let CacheEntry::Ready { bytes, .. } = old.entry
        {
            self.total_bytes = self.total_bytes.saturating_sub(bytes);
        }
        evicted
    }

    fn complete(&mut self, key: (u64, u64), entry: CacheEntry<T>) -> Vec<Arc<T>> {
        let new_bytes = match &entry {
            CacheEntry::Ready { bytes, .. } => *bytes,
            CacheEntry::Pending | CacheEntry::Failed(_) => 0,
        };
        let tick = self.next_tick();
        if let Some(old) = self.entries.insert(
            key,
            CacheSlot {
                entry,
                last_used: tick,
            },
        ) && let CacheEntry::Ready { bytes, .. } = old.entry
        {
            self.total_bytes = self.total_bytes.saturating_sub(bytes);
        }
        self.total_bytes += new_bytes;
        self.evict(self.max_entries, Some(self.max_bytes), Some(key))
    }

    fn drain_ready(&mut self) -> Vec<Arc<T>> {
        let mut drained = Vec::new();
        for (_, slot) in self.entries.drain() {
            if let CacheEntry::Ready { value, .. } = slot.entry {
                drained.push(value);
            }
        }
        self.total_bytes = 0;
        drained
    }

    fn evict(
        &mut self,
        max_entries: usize,
        max_bytes: Option<usize>,
        keep: Option<(u64, u64)>,
    ) -> Vec<Arc<T>> {
        let mut evicted = Vec::new();
        while self.entries.len() > max_entries
            || max_bytes.is_some_and(|limit| self.total_bytes > limit)
        {
            let mut victim: Option<((u64, u64), u64)> = None;
            for (&key, slot) in &self.entries {
                if matches!(slot.entry, CacheEntry::Pending) || keep == Some(key) {
                    continue;
                }
                if victim.is_none_or(|(_, best)| slot.last_used < best) {
                    victim = Some((key, slot.last_used));
                }
            }
            let Some((key, _)) = victim else {
                break;
            };
            if let Some(slot) = self.entries.remove(&key)
                && let CacheEntry::Ready { value, bytes } = slot.entry
            {
                self.total_bytes = self.total_bytes.saturating_sub(bytes);
                evicted.push(value);
            }
        }
        evicted
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    fn bytes(&self) -> usize {
        self.total_bytes
    }
}

struct DiagramJob {
    key: (u64, u64),
    source: String,
    theme: DiagramTheme,
}

struct DiagramCacheState {
    lru: DiagramLru<PreparedDiagram>,
    in_flight: usize,
    queue: VecDeque<DiagramJob>,
}

/// Diagrams rendered for the preview, keyed by source and theme, rendered
/// on a background thread with bounded concurrency like formulas.
#[derive(Clone)]
struct DiagramCache {
    state: Arc<Mutex<DiagramCacheState>>,
    preview: WeakEntity<TextViewState>,
    invalidate_scheduled: Arc<AtomicBool>,
}

impl DiagramCache {
    fn new(preview: &gpui_kit::Entity<TextViewState>) -> Self {
        Self {
            state: Arc::new(Mutex::new(DiagramCacheState {
                lru: DiagramLru::new(DIAGRAM_CACHE_LIMIT, DIAGRAM_CACHE_MAX_BYTES),
                in_flight: 0,
                queue: VecDeque::new(),
            })),
            preview: preview.downgrade(),
            invalidate_scheduled: Arc::new(AtomicBool::new(false)),
        }
    }

    fn get(&self, source: &str, theme: DiagramTheme, cx: &mut App) -> DiagramLookup {
        let key = (content_hash(source), hash_value(&theme));
        let (job, evicted) = {
            let mut state = self.state.lock().expect("diagram cache poisoned");
            match state.lru.get(&key) {
                Some(CacheEntry::Ready { value, .. }) => {
                    return DiagramLookup::Ready(value.clone());
                }
                Some(CacheEntry::Pending) => return DiagramLookup::Waiting,
                Some(CacheEntry::Failed(error)) => return DiagramLookup::Failed(error.clone()),
                None => {}
            }
            let evicted = state.lru.insert_pending(key);
            let pending = DiagramJob {
                key,
                source: source.to_string(),
                theme,
            };
            let job = if state.in_flight < DIAGRAM_MAX_CONCURRENT {
                state.in_flight += 1;
                Some(pending)
            } else {
                state.queue.push_back(pending);
                None
            };
            (job, evicted)
        };
        for diagram in evicted {
            remove_unique_image_asset(diagram, |diagram| &diagram.image, cx);
        }
        if let Some(job) = job {
            self.spawn_render(job, cx);
        }
        DiagramLookup::Waiting
    }

    fn spawn_render(&self, job: DiagramJob, cx: &mut App) {
        let DiagramJob { key, source, theme } = job;
        let id = format!("mermaid-{:x}", key.0);
        let task = cx
            .background_executor()
            .spawn(async move { diagram::render(&source, &theme, &id) });
        let cache = self.clone();
        cx.spawn(async move |cx| {
            let entry = match task.await {
                Ok(diagram) => {
                    let svg_bytes = diagram.svg.into_bytes();
                    let bytes = svg_bytes.len();
                    CacheEntry::Ready {
                        value: Arc::new(PreparedDiagram {
                            image: Arc::new(Image::from_bytes(ImageFormat::Svg, svg_bytes)),
                            width: diagram.width,
                            height: diagram.height,
                        }),
                        bytes,
                    }
                }
                Err(error) => CacheEntry::Failed(error.into()),
            };
            let preview_alive = cache.preview.upgrade().is_some();
            let (evicted, next) = {
                let mut state = cache.state.lock().expect("diagram cache poisoned");
                if preview_alive {
                    let evicted = state.lru.complete(key, entry);
                    let next = state.queue.pop_front();
                    if next.is_none() {
                        state.in_flight = state.in_flight.saturating_sub(1);
                    }
                    (evicted, next)
                } else {
                    state.queue.clear();
                    state.in_flight = state.in_flight.saturating_sub(1);
                    (state.lru.drain_ready(), None)
                }
            };
            cx.update(|cx| {
                for diagram in evicted {
                    remove_unique_image_asset(diagram, |diagram| &diagram.image, cx);
                }
                if preview_alive {
                    if let Some(next) = next {
                        cache.spawn_render(next, cx);
                    }
                    schedule_preview_invalidate(&cache.preview, &cache.invalidate_scheduled, cx);
                }
            });
        })
        .detach();
    }
}

/// `color` as `#rrggbb`, composited over `background` when translucent.
fn hex_over(color: Hsla, background: Hsla) -> String {
    let (fg, bg) = (Rgba::from(color), Rgba::from(background));
    let mix = |f: f32, b: f32| ((f * fg.a + b * (1. - fg.a)).clamp(0., 1.) * 255.).round() as u8;
    format!(
        "#{:02x}{:02x}{:02x}",
        mix(fg.r, bg.r),
        mix(fg.g, bg.g),
        mix(fg.b, bg.b)
    )
}

/// The diagram colors that match the app's theme.
pub(crate) fn diagram_theme(cx: &App) -> DiagramTheme {
    let theme = cx.theme();
    let background = theme.background;
    let hex = |color: Hsla| hex_over(color, background);
    // Shades are tints of the text color over the background, so every
    // theme gets light fills and clear outlines, whatever its own
    // secondary colors are tuned for.
    let tint = |amount: f32| hex(theme.foreground.opacity(amount));
    DiagramTheme {
        dark: theme.is_dark(),
        canvas: hex(background),
        surface: tint(0.045),
        surface_alt: tint(0.09),
        text: hex(theme.foreground),
        subtle_text: hex(theme.muted_foreground),
        border: tint(0.35),
        line: tint(0.55),
        note_background: hex(theme.warning.opacity(0.16)),
        note_border: hex(theme.warning.opacity(0.7)),
        error: hex(theme.danger),
        warning: hex(theme.warning),
        success: hex(theme.success),
        // Distinct hues (themes' chart colors are often shades of one),
        // softened toward the background.
        series: [
            theme.blue,
            theme.green,
            theme.yellow,
            theme.red,
            theme.magenta,
            theme.cyan,
        ]
        .map(|color| hex(color.opacity(0.75)))
        .to_vec(),
        background: hex(background),
    }
}

/// Fenced code blocks marked `mermaid` render as diagrams.
struct MermaidPlugin {
    cache: DiagramCache,
}

impl MarkdownPlugin for MermaidPlugin {
    fn is_block(&self) -> bool {
        true
    }

    fn name(&self) -> &str {
        "mermaid"
    }

    fn parse(&self, node: &Node, cx: &MarkdownParseContext<'_>) -> Option<MarkdownNode> {
        let Node::Code(code) = node else {
            return None;
        };
        if !diagram::is_mermaid(code.lang.as_deref()) {
            return None;
        }
        Some(
            MarkdownNode::new("mermaid", MermaidSource(code.value.clone()))
                .text(code.value.clone())
                .accessibility_label("Mermaid diagram")
                .markdown(cx.node_source(node).unwrap_or(&code.value).to_string()),
        )
    }

    fn render(&self, node: &MarkdownNode, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let source = &node.data::<MermaidSource>().expect("mermaid node data").0;
        let id = SharedString::from(format!("mermaid-{}", content_hash(source)));
        let scale = f32::from(window.rem_size()) / DIAGRAM_FONT_SIZE;
        let theme = diagram_theme(cx);

        let content = match self.cache.get(source, theme, cx) {
            DiagramLookup::Ready(diagram) => {
                let width = diagram.width * scale;
                let source = SharedString::from(source.clone());
                let open = move |window: &mut Window, cx: &mut App| {
                    window.dispatch_action(Box::new(ViewDiagram(source.clone())), cx)
                };
                let open_from_button = open.clone();
                h_flex()
                    .w_full()
                    .justify_center()
                    .child(
                        div()
                            .id(SharedString::from(format!("{id}-view")))
                            .group("diagram")
                            .relative()
                            .w_full()
                            .max_w(px(width))
                            .cursor_pointer()
                            .on_click(move |event, window, cx| {
                                if !event.is_right_click() {
                                    open(window, cx);
                                }
                            })
                            .child(
                                img(diagram.image.clone())
                                    .object_fit(ObjectFit::Contain)
                                    .w_full()
                                    .aspect_ratio(diagram.width / diagram.height),
                            )
                            .child(
                                // Shown on hover, so it's clear a click opens the
                                // diagram larger.
                                div()
                                    .absolute()
                                    .top_1()
                                    .right_1()
                                    .invisible()
                                    .group_hover("diagram", |style| style.visible())
                                    .child(
                                        Button::new(SharedString::from(format!("{id}-expand")))
                                            .icon(Icon::new(IconName::Maximize))
                                            .small()
                                            .outline()
                                            .tooltip(tr!("diagram.open_larger"))
                                            .on_click(move |_, window, cx| {
                                                cx.stop_propagation();
                                                open_from_button(window, cx)
                                            }),
                                    ),
                            ),
                    )
                    .into_any_element()
            }
            DiagramLookup::Waiting => div()
                .h(px(48.))
                .w_full()
                .rounded(cx.theme().radius)
                .bg(cx.theme().muted.opacity(0.5))
                .into_any_element(),
            DiagramLookup::Failed(error) => v_flex()
                .w_full()
                .gap_2()
                .p_3()
                .rounded(cx.theme().radius)
                .border_1()
                .border_color(cx.theme().danger.opacity(0.4))
                .bg(cx.theme().danger.opacity(0.05))
                .child(
                    h_flex()
                        .items_start()
                        .gap_2()
                        .text_sm()
                        .text_color(cx.theme().danger)
                        .child(Icon::new(IconName::TriangleAlert).small().mt_0p5())
                        .child(div().flex_1().min_w_0().child(error)),
                )
                .child(
                    div()
                        .font_family(cx.theme().mono_font_family.clone())
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child(source.trim_end().to_string()),
                )
                .into_any_element(),
        };
        div().id(id).w_full().py_2().child(content)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_github_alerts() {
        let (kind, body) = parse_alert("> [!WARNING]\n> Back up first.\n>\n> - Really.").unwrap();
        assert_eq!(kind, AlertKind::Warning);
        assert_eq!(body, "Back up first.\n\n- Really.");

        assert_eq!(
            parse_alert("> [!tip]").unwrap(),
            (AlertKind::Tip, String::new())
        );
        // The marker must stand alone on the first line.
        assert!(parse_alert("> [!NOTE] inline text").is_none());
        assert!(parse_alert("> Just a quote").is_none());
        assert!(parse_alert("> [!UNKNOWN]\n> text").is_none());
    }

    #[test]
    fn tells_math_from_prices() {
        assert!(is_inline_math("x^2", Some(' ')));
        assert!(!is_inline_math("5 and ", Some('1')));
        assert!(!is_inline_math(" x", None));
        assert!(!is_inline_math("x", Some('0')));
        assert_eq!(display_math_source("$$ a + b $$"), Some("a + b"));
        assert_eq!(display_math_source("$$ $$"), None);
        assert!(is_double_dollar("$$a + b$$"));
        assert!(!is_double_dollar("$a + b$"));
        let (w, h, b) = fit_math_size(1000., 40., 20., 500., 0.45);
        assert_eq!((w, h, b), (500., 20., 10.));
        assert_eq!(fit_math_size(200., 40., 20., 500., 0.45), (200., 40., 20.));
        // Double-dollar inline nodes must still dispatch to `inline-math`.
        let node = inline_math_node_with_style("a + b", "$$a + b$$", MathStyle::Display);
        assert_eq!(node.name(), "inline-math");
        assert_eq!(node.data::<Formula>().unwrap().style, MathStyle::Display);
        // Scale vs Scroll overflow modes.
        assert_eq!(
            math_dimensions(1000., 40., 20., 500., 0.6, MathOverflow::Scale),
            (600., 24., true)
        );
        assert_eq!(
            math_dimensions(1000., 40., 20., 500., 0.6, MathOverflow::Scroll),
            (1000., 40., true)
        );
        assert_eq!(
            math_dimensions(300., 40., 20., 500., 0.6, MathOverflow::Scroll),
            (300., 40., false)
        );
    }

    #[test]
    fn splits_embedded_display_math_paragraphs() {
        let parse_first_paragraph = |source: &str| {
            let root =
                markdown::to_mdast(source, &crate::analysis::preview_parse_options()).unwrap();
            fn find<'a>(node: &'a Node) -> Option<&'a markdown::mdast::Paragraph> {
                match node {
                    Node::Paragraph(p) => Some(p),
                    Node::Root(r) => r.children.iter().find_map(find),
                    Node::List(l) => l.children.iter().find_map(find),
                    Node::ListItem(i) => i.children.iter().find_map(find),
                    Node::Blockquote(b) => b.children.iter().find_map(find),
                    _ => None,
                }
            }
            let p = find(&root).expect("paragraph");
            let pos = p.position.as_ref().unwrap();
            let slice = &source[pos.start.offset..pos.end.offset];
            split_embedded_display_math(p, slice, source)
        };

        let s1 = "- **最优期望罚款 Eq. (11)**： $$ \\pi^* = \\tau^* \\tag{11} $$";
        assert_eq!(
            parse_first_paragraph(s1),
            Some(vec![
                ParagraphPart::Markdown("**最优期望罚款 Eq. (11)**：".to_string()),
                ParagraphPart::DisplayMath("\\pi^* = \\tau^* \\tag{11}".to_string()),
            ])
        );

        let s2 = "$$ \\xi_p = \\lambda \\tag{12} $$ 其中需求超弹性";
        assert_eq!(
            parse_first_paragraph(s2),
            Some(vec![
                ParagraphPart::DisplayMath("\\xi_p = \\lambda \\tag{12}".to_string()),
                ParagraphPart::Markdown("其中需求超弹性".to_string()),
            ])
        );

        let s3 = "a $x$ b $$y$$ c $z$ d";
        assert_eq!(
            parse_first_paragraph(s3),
            Some(vec![
                ParagraphPart::Markdown("a $x$ b".to_string()),
                ParagraphPart::DisplayMath("y".to_string()),
                ParagraphPart::Markdown("c $z$ d".to_string()),
            ])
        );

        let s4 = "costs $5 and $10 with $x$";
        assert_eq!(parse_first_paragraph(s4), None);

        let s5 = "- first line\n  continuation $$z = 1$$\n  tail line";
        assert_eq!(
            parse_first_paragraph(s5),
            Some(vec![
                ParagraphPart::Markdown("first line\ncontinuation".to_string()),
                ParagraphPart::DisplayMath("z = 1".to_string()),
                ParagraphPart::Markdown("tail line".to_string()),
            ])
        );
    }

    #[test]
    fn composites_translucent_colors() {
        let white: Hsla = gpui_kit::rgb(0xffffff).into();
        let black: Hsla = gpui_kit::rgb(0x000000).into();
        assert_eq!(hex_over(black, white), "#000000");
        assert_eq!(hex_over(black.opacity(0.5), white), "#808080");
        assert_eq!(hex_over(gpui_kit::rgb(0x0969da).into(), black), "#0969da");
    }

    #[test]
    fn extension_roots_release_weak_plugin_references() {
        struct WeakPlugin(#[allow(dead_code)] Weak<OnceLock<MarkdownExtensions>>);

        impl MarkdownPlugin for WeakPlugin {
            fn is_block(&self) -> bool {
                true
            }

            fn name(&self) -> &str {
                "weak-test"
            }

            fn parse(&self, _: &Node, _: &MarkdownParseContext<'_>) -> Option<MarkdownNode> {
                None
            }

            fn render(&self, _: &MarkdownNode, _: &mut Window, _: &mut App) -> impl IntoElement {
                div().into_any_element()
            }
        }

        let full = Arc::new(OnceLock::new());
        let segment = Arc::new(OnceLock::new());
        let nested = Arc::new(OnceLock::new());

        let extensions = MarkdownExtensions::default()
            .plugin(WeakPlugin(Arc::downgrade(&full)))
            .plugin(WeakPlugin(Arc::downgrade(&segment)))
            .plugin(WeakPlugin(Arc::downgrade(&nested)));
        assert!(full.set(extensions.clone()).is_ok());
        assert!(segment.set(extensions.clone()).is_ok());
        assert!(nested.set(extensions.clone()).is_ok());

        let roots = ExtensionRoots(vec![full, segment, nested]);
        let weak_roots = roots.downgrade_all();
        assert_eq!(weak_roots.len(), 3);
        assert!(weak_roots.iter().all(|weak| weak.strong_count() == 1));
        assert!(weak_roots.iter().all(|weak| weak.upgrade().is_some()));

        drop(extensions);
        drop(roots);

        assert!(weak_roots.iter().all(|weak| weak.upgrade().is_none()));
    }

    #[test]
    fn math_lru_evicts_lru_by_count_and_bytes_without_evicting_pending() {
        let key = |tex: &str, style: MathStyle, size: f32, rgba: u32| MathKey {
            tex: tex.to_string(),
            style,
            font_size_bits: size.to_bits(),
            rgba,
        };
        let a = key("a", MathStyle::Inline, 16., 1);
        let b = key("b", MathStyle::Inline, 16., 1);
        let c = key("c", MathStyle::Inline, 16., 1);

        let mut lru = MathLru::new(2, 100);
        assert!(lru.insert_pending(a.clone()).is_empty());
        assert!(
            lru.complete(
                &a,
                CacheEntry::Ready {
                    value: Arc::new(1u32),
                    bytes: 10,
                }
            )
            .is_empty()
        );
        assert!(lru.insert_pending(b.clone()).is_empty());
        assert!(
            lru.complete(
                &b,
                CacheEntry::Ready {
                    value: Arc::new(2u32),
                    bytes: 10,
                }
            )
            .is_empty()
        );
        // Borrowed lookup hits only exact (tex, style, size, rgba).
        assert!(matches!(
            lru.get("a", MathStyle::Inline, 16f32.to_bits(), 1),
            Some(CacheEntry::Ready { value, .. }) if **value == 1
        ));
        assert!(
            lru.get("a", MathStyle::Display, 16f32.to_bits(), 1)
                .is_none()
        );
        // Inserting `c` evicts least-recently-used `b`, keeping `a`.
        let evicted = lru.insert_pending(c.clone());
        assert_eq!(evicted.len(), 1);
        assert_eq!(*evicted[0], 2);
        assert_eq!(lru.len(), 2);
        assert!(
            lru.get("b", MathStyle::Inline, 16f32.to_bits(), 1)
                .is_none()
        );

        // Pending entries are never evicted when over count.
        let mut pending_only = MathLru::<u32>::new(2, 100);
        assert!(pending_only.insert_pending(a.clone()).is_empty());
        assert!(pending_only.insert_pending(b.clone()).is_empty());
        assert!(pending_only.insert_pending(c.clone()).is_empty());
        assert_eq!(pending_only.len(), 3);

        // Byte-budget eviction removes oldest ready entry, never the just-completed one.
        let mut bytes_lru = MathLru::new(10, 20);
        bytes_lru.insert_pending(a.clone());
        bytes_lru.complete(
            &a,
            CacheEntry::Ready {
                value: Arc::new(1u32),
                bytes: 8,
            },
        );
        bytes_lru.insert_pending(b.clone());
        bytes_lru.complete(
            &b,
            CacheEntry::Ready {
                value: Arc::new(2u32),
                bytes: 8,
            },
        );
        assert!(
            bytes_lru
                .get("a", MathStyle::Inline, 16f32.to_bits(), 1)
                .is_some()
        );
        bytes_lru.insert_pending(c.clone());
        let evicted = bytes_lru.complete(
            &c,
            CacheEntry::Ready {
                value: Arc::new(3u32),
                bytes: 8,
            },
        );
        assert_eq!(evicted.len(), 1);
        assert_eq!(*evicted[0], 2);
        assert_eq!(bytes_lru.bytes(), 16);
        assert!(
            bytes_lru
                .get("a", MathStyle::Inline, 16f32.to_bits(), 1)
                .is_some()
        );
        assert!(
            bytes_lru
                .get("c", MathStyle::Inline, 16f32.to_bits(), 1)
                .is_some()
        );

        // Completing a single oversized entry keeps it and evicts older entries.
        let d = key("d", MathStyle::Display, 20., 2);
        bytes_lru.insert_pending(d.clone());
        let evicted = bytes_lru.complete(
            &d,
            CacheEntry::Ready {
                value: Arc::new(4u32),
                bytes: 30,
            },
        );
        assert_eq!(evicted.len(), 2);
        assert_eq!(bytes_lru.len(), 1);
        assert_eq!(bytes_lru.bytes(), 30);
        assert!(
            bytes_lru
                .get("d", MathStyle::Display, 20f32.to_bits(), 2)
                .is_some()
        );
    }

    #[test]
    fn diagram_lru_evicts_lru_by_count_and_bytes_and_hashes_theme_structurally() {
        let mut lru = DiagramLru::new(2, 20);
        assert!(lru.insert_pending((1, 0)).is_empty());
        assert!(
            lru.complete(
                (1, 0),
                CacheEntry::Ready {
                    value: Arc::new(10u32),
                    bytes: 10,
                }
            )
            .is_empty()
        );
        assert!(lru.insert_pending((2, 0)).is_empty());
        assert!(
            lru.complete(
                (2, 0),
                CacheEntry::Ready {
                    value: Arc::new(20u32),
                    bytes: 10,
                }
            )
            .is_empty()
        );
        assert!(lru.get(&(1, 0)).is_some());
        let evicted = lru.insert_pending((3, 0));
        assert_eq!(evicted.len(), 1);
        assert_eq!(*evicted[0], 20);
        let evicted = lru.complete(
            (3, 0),
            CacheEntry::Ready {
                value: Arc::new(30u32),
                bytes: 15,
            },
        );
        assert_eq!(evicted.len(), 1);
        assert_eq!(*evicted[0], 10);
        assert_eq!(lru.len(), 1);
        assert_eq!(lru.bytes(), 15);

        let light = DiagramTheme::document();
        let mut dark = light.clone();
        dark.dark = true;
        assert_eq!(hash_value(&light), hash_value(&light.clone()));
        assert_ne!(hash_value(&light), hash_value(&dark));
    }

    #[test]
    fn math_wheel_guard_holds_at_edge_without_extending() {
        let mut guard = MathWheelGuard::default();
        let t0 = Instant::now();

        // Already at left edge with no recent move: pass straight through.
        assert_eq!(
            guard.handle(px(0.), px(200.), px(40.), t0),
            WheelAction::PassThrough
        );

        // Scroll right into the middle, then land on the right edge (-200).
        assert_eq!(
            guard.handle(px(0.), px(200.), px(-120.), t0),
            WheelAction::ScrollTo(px(-120.))
        );
        assert_eq!(
            guard.handle(
                px(-120.),
                px(200.),
                px(-120.),
                t0 + Duration::from_millis(50)
            ),
            WheelAction::ScrollTo(px(-200.))
        );

        // Overshoot ticks inside 300ms are absorbed without extending expiry.
        assert_eq!(
            guard.handle(
                px(-200.),
                px(200.),
                px(-40.),
                t0 + Duration::from_millis(200)
            ),
            WheelAction::Absorb
        );
        assert_eq!(
            guard.handle(
                px(-200.),
                px(200.),
                px(-40.),
                t0 + Duration::from_millis(340)
            ),
            WheelAction::Absorb
        );

        // Reversing direction responds immediately even during the edge hold.
        assert_eq!(
            guard.handle(
                px(-200.),
                px(200.),
                px(40.),
                t0 + Duration::from_millis(345)
            ),
            WheelAction::ScrollTo(px(-160.))
        );

        // Land on the right edge again and verify expiry releases after 300ms.
        let t1 = t0 + Duration::from_millis(400);
        assert_eq!(
            guard.handle(px(-160.), px(200.), px(-80.), t1),
            WheelAction::ScrollTo(px(-200.))
        );
        assert_eq!(
            guard.handle(
                px(-200.),
                px(200.),
                px(-40.),
                t1 + Duration::from_millis(300)
            ),
            WheelAction::PassThrough
        );

        // No overflow always passes through and clears any stale hold.
        assert_eq!(
            guard.handle(px(0.), px(0.), px(-40.), t1),
            WheelAction::PassThrough
        );
    }
}
