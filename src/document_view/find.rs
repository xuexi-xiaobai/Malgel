//! Read-only Find bar for Preview and Live Preview modes.
//!
//! Preview mode searches the rendered plain text from [`TextViewState::rendered_text`]
//! and highlights all matches with a stronger accent on the active match.
//! Live Preview mode searches the Markdown source, maps only the active match
//! through [`RenderedText::range_for_source`] when it is outside the active
//! custom live node, and otherwise scrolls to and flashes its top-level block
//! without opening, closing, or mutating the live editor.

use std::{ops::Range, rc::Rc};

use gpui_kit::{
    AnyElement, Context, Entity, Hsla, InteractiveElement as _, IntoElement, MouseButton,
    ParentElement as _, SharedString, Styled as _, Subscription, Window,
    base::input::SearchMatcher,
    component::{
        ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _,
        button::{Button, ButtonVariants as _},
        h_flex,
        input::{Escape, Input, InputState, Rope},
    },
    div,
    prelude::FluentBuilder as _,
    px,
};

use super::DocumentView;

/// Maximum length (in Unicode scalar values) accepted when prefilling the find
/// box from the current selection.
const MAX_PREFILL_CHARS: usize = 200;
/// Characters of surrounding context shown on each side of a Live Preview
/// match when the match falls inside an active or unmapped block.
pub(super) const SNIPPET_RADIUS_CHARS: usize = 16;

/// Which text surface the read-only find bar searches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FindMode {
    Preview,
    Live,
}

/// Pure, presentation-independent matching and navigation state.
#[derive(Clone, Debug)]
pub(super) struct FindState {
    mode: FindMode,
    query: String,
    case_insensitive: bool,
    matcher: SearchMatcher,
    has_text: bool,
}

impl FindState {
    pub(super) fn new(mode: FindMode) -> Self {
        Self {
            mode,
            query: String::new(),
            case_insensitive: true,
            matcher: SearchMatcher::new(),
            has_text: false,
        }
    }

    pub(super) fn mode(&self) -> FindMode {
        self.mode
    }

    pub(super) fn set_mode(&mut self, mode: FindMode) -> bool {
        if self.mode == mode {
            return false;
        }
        self.mode = mode;
        self.has_text = false;
        let mut matcher = SearchMatcher::new();
        matcher.update_query(&self.query, self.case_insensitive);
        self.matcher = matcher;
        true
    }

    pub(super) fn query(&self) -> &str {
        &self.query
    }

    pub(super) fn has_text(&self) -> bool {
        self.has_text
    }

    /// Update the query string. Returns `true` when it changed.
    pub(super) fn set_query(&mut self, query: &str) -> bool {
        if self.query == query {
            return false;
        }
        self.query.clear();
        self.query.push_str(query);
        self.matcher
            .update_query(&self.query, self.case_insensitive);
        true
    }

    /// Update the searched text. `SearchMatcher` skips rescanning when equal.
    pub(super) fn sync_text(&mut self, text: &str) {
        let rope = Rope::from(text);
        self.matcher.update(&rope);
        self.has_text = true;
    }

    pub(super) fn matched_ranges(&self) -> Rc<Vec<Range<usize>>> {
        self.matcher.matched_ranges()
    }

    pub(super) fn current_match(&self) -> Option<(usize, usize, Range<usize>)> {
        let ix = self.matcher.current()?;
        let ranges = self.matcher.matched_ranges();
        let range = ranges.get(ix)?.clone();
        Some((ix, ranges.len(), range))
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.matcher.len()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.matcher.is_empty()
    }

    pub(super) fn step(&mut self, forward: bool) -> Option<Range<usize>> {
        if forward {
            self.matcher.next()
        } else {
            self.matcher.next_back()
        }
    }

    pub(super) fn clear_snapshot(&mut self) {
        self.has_text = false;
        let mut matcher = SearchMatcher::new();
        matcher.update_query(&self.query, self.case_insensitive);
        self.matcher = matcher;
    }
}

/// Filter a selection string before using it to prefill the find input.
pub(super) fn sanitize_prefill(text: &str) -> Option<String> {
    if text.is_empty() || text.contains(['\n', '\r']) {
        return None;
    }
    if text.chars().count() > MAX_PREFILL_CHARS {
        return None;
    }
    Some(text.to_string())
}

/// Return the highlight palette `(all_matches, active_match)` from the active theme.
pub(super) fn highlight_colors(cx: &gpui_kit::App) -> (Hsla, Hsla) {
    let warning = cx.theme().warning;
    (warning.opacity(0.24), warning.opacity(0.55))
}

/// Locate the top-level block containing `offset`, or the nearest fallback block.
pub(super) fn block_index_for_offset(blocks: &[Range<usize>], offset: usize) -> Option<usize> {
    if blocks.is_empty() {
        return None;
    }
    blocks
        .iter()
        .position(|block| block.start <= offset && offset <= block.end)
        .or_else(|| blocks.iter().position(|block| block.end >= offset))
        .or(Some(blocks.len() - 1))
}

/// Build a single-line UTF-8-safe context snippet around `range`.
pub(super) fn context_snippet(text: &str, range: &Range<usize>, radius_chars: usize) -> String {
    let start = floor_char_boundary(text, range.start);
    let end = ceil_char_boundary(text, range.end.max(start));
    if text.is_empty() || start >= end {
        return String::new();
    }
    let prefix_chars: Vec<(usize, char)> = text[..start].char_indices().collect();
    let (snippet_start, truncated_start) = if prefix_chars.len() > radius_chars {
        (prefix_chars[prefix_chars.len() - radius_chars].0, true)
    } else {
        (0, false)
    };
    let mut suffix_iter = text[end..].char_indices();
    let (snippet_end, truncated_end) = match suffix_iter.nth(radius_chars) {
        Some((rel, _)) => (end + rel, true),
        None => (text.len(), false),
    };
    let raw = &text[snippet_start..snippet_end];
    let mut out = String::with_capacity(raw.len() + 6);
    if truncated_start {
        out.push('…');
    }
    let mut last_was_space = false;
    for ch in raw.chars() {
        if matches!(ch, '\n' | '\r' | '\t') {
            if !last_was_space {
                out.push(' ');
                last_was_space = true;
            }
        } else {
            out.push(ch);
            last_was_space = ch == ' ';
        }
    }
    if truncated_end {
        out.push('…');
    }
    out.trim().to_string()
}

fn floor_char_boundary(text: &str, offset: usize) -> usize {
    let mut offset = offset.min(text.len());
    while !text.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

fn ceil_char_boundary(text: &str, offset: usize) -> usize {
    let mut offset = offset.min(text.len());
    while !text.is_char_boundary(offset) {
        offset += 1;
    }
    offset
}

/// Lazily initialized read-only find bar owned by [`DocumentView`].
pub(super) struct PreviewFind {
    pub(super) open: bool,
    pub(super) input: Entity<InputState>,
    pub(super) state: FindState,
    /// Last `RenderedText` snapshot observed so `set_range_highlights` notifying
    /// the preview never triggers a re-match loop.
    pub(super) last_rendered: Option<gpui_kit::base::text::RenderedText>,
    /// Last Markdown source synced in Live mode.
    pub(super) last_source: Option<SharedString>,
    /// Last highlight colors `(all, active)` applied, refreshed on theme change.
    pub(super) last_colors: Option<(Hsla, Hsla)>,
    /// Short snippet shown in Live mode when the active hit is inside an active
    /// custom live node or has no rendered source mapping.
    pub(super) snippet: Option<String>,
    _subscription: Subscription,
}

impl PreviewFind {
    pub(super) fn new(
        input: Entity<InputState>,
        mode: FindMode,
        subscription: Subscription,
    ) -> Self {
        Self {
            open: false,
            input,
            state: FindState::new(mode),
            last_rendered: None,
            last_source: None,
            last_colors: None,
            snippet: None,
            _subscription: subscription,
        }
    }

    pub(super) fn open_with(
        &mut self,
        mode: FindMode,
        prefill: Option<&str>,
        window: &mut Window,
        cx: &mut Context<DocumentView>,
    ) {
        self.open = true;
        if self.state.set_mode(mode) {
            self.last_rendered = None;
            self.last_source = None;
            self.snippet = None;
        }
        // Force a fresh check against the current snapshot when reopening.
        self.last_rendered = None;
        self.last_source = None;
        self.last_colors = None;
        self.input.update(cx, |input, cx| {
            if let Some(query) = prefill {
                input.set_value(query.to_string(), window, cx);
            }
            input.focus(window, cx);
            input.select_all(window, cx);
        });
        let query = self.input.read(cx).value();
        self.state.set_query(&query);
    }

    pub(super) fn close(&mut self) {
        self.open = false;
        self.last_rendered = None;
        self.last_source = None;
        self.last_colors = None;
        self.snippet = None;
        self.state.clear_snapshot();
    }

    pub(super) fn render(&self, cx: &mut Context<DocumentView>) -> AnyElement {
        let query_empty = self.state.query().is_empty();
        let current = self.state.current_match();
        let has_matches = current.is_some();
        let count_label = if query_empty {
            None
        } else if let Some((ix, total, _)) = current {
            Some(tr!("find.count", current = ix + 1, total = total))
        } else {
            Some(tr!("find.no_results"))
        };
        let snippet = self
            .snippet
            .as_ref()
            .filter(|_| self.state.mode() == FindMode::Live && has_matches)
            .cloned();
        let theme = cx.theme();
        let bg = theme.popover;
        let fg = theme.popover_foreground;
        let border = theme.border;
        let muted = theme.muted_foreground;

        h_flex()
            .id("preview-find-bar")
            .absolute()
            .top_2()
            .right_4()
            .occlude()
            .items_center()
            .gap_1p5()
            .px_2()
            .py_1p5()
            .bg(bg)
            .text_color(fg)
            .border_1()
            .border_color(border)
            .rounded_md()
            .shadow_md()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
            .on_scroll(|_, _, cx| cx.stop_propagation())
            .on_action(cx.listener(|this, _: &Escape, window, cx| {
                this.close_preview_find(true, window, cx);
                cx.stop_propagation();
            }))
            .child(Icon::new(IconName::Search).xsmall().text_color(muted))
            .child(
                div().w(px(190.)).child(
                    Input::new(&self.input)
                        .small()
                        .w_full()
                        .focus_bordered(false)
                        .shadow_none(),
                ),
            )
            .when_some(snippet, |this, snippet| {
                this.child(
                    div()
                        .max_w(px(140.))
                        .text_xs()
                        .text_color(muted)
                        .truncate()
                        .child(snippet),
                )
            })
            .when_some(count_label, |this, label| {
                this.child(
                    div()
                        .text_xs()
                        .text_color(muted)
                        .whitespace_nowrap()
                        .px_1()
                        .child(label),
                )
            })
            .child(
                Button::new("preview-find-prev")
                    .ghost()
                    .xsmall()
                    .icon(Icon::new(IconName::ChevronUp))
                    .tooltip(tr!("find.previous"))
                    .disabled(!has_matches)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.step_preview_find(false, cx);
                    })),
            )
            .child(
                Button::new("preview-find-next")
                    .ghost()
                    .xsmall()
                    .icon(Icon::new(IconName::ChevronDown))
                    .tooltip(tr!("find.next"))
                    .disabled(!has_matches)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.step_preview_find(true, cx);
                    })),
            )
            .child(
                Button::new("preview-find-close")
                    .ghost()
                    .xsmall()
                    .icon(Icon::new(IconName::Close))
                    .tooltip(tr!("find.close"))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.close_preview_find(true, window, cx);
                    })),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_query_and_zero_hits() {
        let mut state = FindState::new(FindMode::Preview);
        state.sync_text("Hello world");
        assert!(state.query().is_empty());
        assert!(state.is_empty());
        assert_eq!(state.current_match(), None);
        assert_eq!(state.step(true), None);
        assert_eq!(state.step(false), None);

        assert!(state.set_query("missing"));
        assert!(!state.query().is_empty());
        assert!(state.is_empty());
        assert_eq!(state.len(), 0);
        assert_eq!(state.current_match(), None);
    }

    #[test]
    fn multiple_hits_ascii_case_insensitive_and_wrap_around() {
        let mut state = FindState::new(FindMode::Preview);
        state.sync_text("Alpha beta ALPHA gamma alpha");
        state.set_query("alpha");
        assert_eq!(state.len(), 3);
        assert_eq!(state.current_match(), Some((0, 3, 0..5)));

        assert_eq!(state.step(true), Some(11..16));
        assert_eq!(state.current_match(), Some((1, 3, 11..16)));
        assert_eq!(state.step(true), Some(23..28));
        assert_eq!(state.step(true), Some(0..5));
        assert_eq!(state.current_match(), Some((0, 3, 0..5)));

        assert_eq!(state.step(false), Some(23..28));
        assert_eq!(state.current_match(), Some((2, 3, 23..28)));
        assert_eq!(state.step(false), Some(11..16));
    }

    #[test]
    fn cjk_and_emoji_utf8_offsets_stay_on_char_boundaries() {
        let text = "你好😀世界 Hello 你好😀";
        let mut state = FindState::new(FindMode::Live);
        state.sync_text(text);
        state.set_query("你好😀");
        let ranges = state.matched_ranges();
        assert_eq!(ranges.len(), 2);
        for range in ranges.iter() {
            assert!(text.is_char_boundary(range.start));
            assert!(text.is_char_boundary(range.end));
            assert_eq!(&text[range.clone()], "你好😀");
        }
    }

    #[test]
    fn snippet_truncates_safely_at_char_boundaries_and_collapses_newlines() {
        let text = "前面有一段非常长的中文文本\n你好😀世界\t后面也有一段非常长的文字";
        let start = text.find("你好😀").unwrap();
        let range = start..start + "你好😀".len();
        let snippet = context_snippet(text, &range, 4);
        assert!(snippet.starts_with('…'));
        assert!(snippet.ends_with('…'));
        assert!(snippet.contains("你好😀"));
        assert!(!snippet.contains('\n'));
        assert!(!snippet.contains('\t'));

        // Mid-char byte indices are clamped safely without panicking.
        let unaligned = (start + 1)..(start + "你好😀".len() - 1);
        let safe = context_snippet(text, &unaligned, 2);
        assert!(!safe.is_empty());
    }

    #[test]
    fn mode_change_and_snapshot_clear_reset_has_text() {
        let mut state = FindState::new(FindMode::Preview);
        state.sync_text("needle in haystack");
        state.set_query("needle");
        assert!(state.has_text());
        assert_eq!(state.len(), 1);

        assert!(state.set_mode(FindMode::Live));
        assert!(!state.has_text());
        assert_eq!(state.len(), 0);
        state.sync_text("needle one needle two");
        assert!(state.has_text());
        assert_eq!(state.len(), 2);

        state.clear_snapshot();
        assert!(!state.has_text());
        assert_eq!(state.len(), 0);
        assert!(state.matched_ranges().is_empty());
        assert_eq!(state.query(), "needle");
    }

    #[test]
    fn prefill_rejects_empty_multiline_and_oversized_text() {
        assert_eq!(sanitize_prefill(""), None);
        assert_eq!(sanitize_prefill("line1\nline2"), None);
        assert_eq!(sanitize_prefill("line1\rline2"), None);
        assert_eq!(sanitize_prefill(&"a".repeat(MAX_PREFILL_CHARS + 1)), None);
        assert_eq!(
            sanitize_prefill("你好 world"),
            Some("你好 world".to_string())
        );
    }
}
