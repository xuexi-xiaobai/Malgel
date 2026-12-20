//! Preview extensions beyond CommonMark and GFM: GitHub alerts, math,
//! Mermaid diagrams and inline HTML (see `html_inline`).

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock, Weak},
};

use gpui_kit::assets::IconName;
use gpui_kit::{
    AnyElement, App, FontWeight, Hsla, Image, ImageFormat, InteractiveElement as _, IntoElement,
    ObjectFit, ParentElement as _, Rgba, ScrollHandle, SharedString,
    StatefulInteractiveElement as _, Styled as _, StyledImage as _, WeakEntity, Window,
    base::{InteractiveElementExt as _, TextViewState},
    component::{
        ActiveTheme as _, Icon, Sizable as _,
        button::Button,
        h_flex,
        scroll::{ScrollableMask, Scrollbar, ScrollbarMode},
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

/// A rendered formula ready to paint.
struct PreparedMath {
    image: Arc<Image>,
    width: f32,
    height: f32,
    baseline: f32,
}

enum MathEntry {
    Pending,
    Ready(Arc<PreparedMath>),
    Failed(SharedString),
}

/// LaTeX source, style, font size (as bits) and RGBA color.
type MathKey = (String, MathStyle, u32, u32);

/// Formulas rendered for the preview, keyed by source, style, size and
/// color. Rendering runs on a background thread; the preview is asked to
/// lay out again once a formula is ready.
#[derive(Clone)]
pub(crate) struct MathCache {
    entries: Arc<Mutex<HashMap<MathKey, MathEntry>>>,
    preview: WeakEntity<TextViewState>,
}

/// Computer Modern has a smaller x-height than interface sans-serif fonts;
/// scale formulas so they read at the same size as the text around them.
pub(crate) const INLINE_MATH_SCALE: f32 = 1.15;
/// Display formulas are set a little larger again, as in print.
pub(crate) const DISPLAY_MATH_SCALE: f32 = 1.3;

/// Formulas kept before the cache starts over.
const MATH_CACHE_LIMIT: usize = 512;

enum Lookup {
    Ready(Arc<PreparedMath>),
    Waiting,
    Failed(SharedString),
}

impl MathCache {
    fn new(preview: &gpui_kit::Entity<TextViewState>) -> Self {
        Self {
            entries: Arc::default(),
            preview: preview.downgrade(),
        }
    }

    /// The prepared formula, starting its rendering when it is new.
    fn get(&self, formula: &Formula, font_size: f32, color: Hsla, cx: &mut App) -> Lookup {
        let rgba = Rgba::from(color);
        let key = (
            formula.tex.clone(),
            formula.style,
            font_size.to_bits(),
            u32::from(rgba),
        );
        let mut entries = self.entries.lock().expect("math cache poisoned");
        match entries.get(&key) {
            Some(MathEntry::Ready(math)) => return Lookup::Ready(math.clone()),
            Some(MathEntry::Pending) => return Lookup::Waiting,
            Some(MathEntry::Failed(error)) => return Lookup::Failed(error.clone()),
            None => {}
        }
        if entries.len() >= MATH_CACHE_LIMIT {
            entries.retain(|_, entry| matches!(entry, MathEntry::Pending));
        }
        entries.insert(key.clone(), MathEntry::Pending);
        drop(entries);

        let color = format!("#{:08x}", u32::from(rgba));
        let (tex, style) = (formula.tex.clone(), formula.style);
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
                    MathEntry::Ready(Arc::new(PreparedMath {
                        image: Arc::new(Image::from_bytes(ImageFormat::Svg, svg.svg.into_bytes())),
                        width: svg.width.ceil(),
                        height,
                        baseline: svg.baseline.clamp(0., height),
                    }))
                }
                Err(error) => MathEntry::Failed(error.into()),
            };
            cache
                .entries
                .lock()
                .expect("math cache poisoned")
                .insert(key, entry);
            _ = cache
                .preview
                .update(cx, |preview, cx| preview.invalidate_inline_layout(cx));
        })
        .detach();
        Lookup::Waiting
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
    v_flex()
        .w_full()
        .gap_1()
        .child(
            div()
                .relative()
                .w_full()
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
                .child(ScrollableMask::vertical_wheel(&scroll_handle)),
        )
        .child(
            // Keep the scrollbar in its own strip below the formula and bind
            // its viewport to this strip so it never overlays subscripts or
            // underbraces.
            div().relative().w_full().h(px(18.)).child(
                Scrollbar::horizontal(&scroll_handle)
                    .id(SharedString::from(format!("{id}-sb")))
                    .mode(ScrollbarMode::Always)
                    .viewport_from_layout(),
            ),
        )
        .into_any_element()
}

/// Floating rendered formula preview shown beneath an expanded formula while
/// editing it in Live Preview (styled like Typora's math preview popover).
pub(crate) fn render_math_preview_popover(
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
                        SharedString::from(format!("math-popover-{}", content_hash(tex))),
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
        match node.data::<MathBlockData>().expect("math node data") {
            MathBlockData::Single(formula) => render_display_math_block(
                SharedString::from(format!("math-{}", content_hash(&formula.tex))),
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
                                stack = stack.child(nested_view(
                                    SharedString::from(format!("math-seg-{key}-{ix}")),
                                    md.clone().into(),
                                    extensions.clone(),
                                    &self.env,
                                ));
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
                                    "math-seg-{key}-{ix}-{}",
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

enum DiagramEntry {
    Pending,
    Ready(Arc<PreparedDiagram>),
    Failed(SharedString),
}

enum DiagramLookup {
    Ready(Arc<PreparedDiagram>),
    Waiting,
    Failed(SharedString),
}

/// Diagrams kept before the cache starts over.
const DIAGRAM_CACHE_LIMIT: usize = 128;
/// Diagrams are laid out for this text size and scaled with the preview's.
const DIAGRAM_FONT_SIZE: f32 = 16.;

/// Diagrams rendered for the preview, keyed by source and theme, rendered
/// on a background thread like formulas.
#[derive(Clone)]
struct DiagramCache {
    entries: Arc<Mutex<HashMap<(u64, u64), DiagramEntry>>>,
    preview: WeakEntity<TextViewState>,
}

impl DiagramCache {
    fn new(preview: &gpui_kit::Entity<TextViewState>) -> Self {
        Self {
            entries: Arc::default(),
            preview: preview.downgrade(),
        }
    }

    fn get(&self, source: &str, theme: DiagramTheme, cx: &mut App) -> DiagramLookup {
        let key = (content_hash(source), content_hash(&format!("{theme:?}")));
        let mut entries = self.entries.lock().expect("diagram cache poisoned");
        match entries.get(&key) {
            Some(DiagramEntry::Ready(diagram)) => return DiagramLookup::Ready(diagram.clone()),
            Some(DiagramEntry::Pending) => return DiagramLookup::Waiting,
            Some(DiagramEntry::Failed(error)) => return DiagramLookup::Failed(error.clone()),
            None => {}
        }
        if entries.len() >= DIAGRAM_CACHE_LIMIT {
            entries.retain(|_, entry| matches!(entry, DiagramEntry::Pending));
        }
        entries.insert(key, DiagramEntry::Pending);
        drop(entries);

        let source = source.to_string();
        let id = format!("mermaid-{:x}", key.0);
        let task = cx
            .background_executor()
            .spawn(async move { diagram::render(&source, &theme, &id) });
        let cache = self.clone();
        cx.spawn(async move |cx| {
            let entry = match task.await {
                Ok(diagram) => DiagramEntry::Ready(Arc::new(PreparedDiagram {
                    image: Arc::new(Image::from_bytes(
                        ImageFormat::Svg,
                        diagram.svg.into_bytes(),
                    )),
                    width: diagram.width,
                    height: diagram.height,
                })),
                Err(error) => DiagramEntry::Failed(error.into()),
            };
            cache
                .entries
                .lock()
                .expect("diagram cache poisoned")
                .insert(key, entry);
            _ = cache
                .preview
                .update(cx, |preview, cx| preview.invalidate_inline_layout(cx));
        })
        .detach();
        DiagramLookup::Waiting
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
}
