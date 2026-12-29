//! One open document: its text and where it lives, the editor and preview
//! showing it, and everything that follows its edits (statistics, scroll
//! sync, spelling, crash recovery).

mod find;

use std::{
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use gpui_kit::{
    App, AppContext as _, ClipboardEntry, ClipboardItem, Context, Entity, EntityInputHandler as _,
    EventEmitter, FocusHandle, Focusable as _, HighlightStyle, InteractiveElement as _,
    IntoElement, KeyDownEvent, ListOffset, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, ParentElement as _, Pixels, Point, Render, ScrollEvent, SharedString,
    Styled as _, Subscription, Task, Window,
    assets::IconName,
    base::{
        GlobalState, TextView, TextViewState,
        actions::{SelectDown, SelectLeft, SelectRight, SelectUp},
        input::{Diagnostic, DiagnosticSeverity},
        text::RangeHighlight,
    },
    canvas,
    component::{
        ActiveTheme as _, ElementExt as _, Icon, RopeExt as _, Sizable as _, Theme,
        button::Button,
        clipboard::Clipboard,
        h_flex,
        input::{
            Backspace, Copy, Cut, Delete, Editor, EditorState, Enter, Escape, IndentInline,
            InputEvent, InputState, MoveDown, MoveEnd, MoveHome, MoveLeft, MoveRight, MoveToEnd,
            MoveToEndOfLine, MoveToNextWord, MoveToPreviousWord, MoveToStart, MoveToStartOfLine,
            MoveUp, OutdentInline, Paste, Redo, Replace, Search, SelectAll, SelectToEnd,
            SelectToEndOfLine, SelectToNextWordEnd, SelectToPreviousWordStart, SelectToStart,
            SelectToStartOfLine, TabSize, TextDecoration, TextDecorationCollection, Undo,
        },
        menu::{ContextMenuExt as _, PopupMenuItem},
        native_menu::NativeMenu,
        resizable::{h_resizable, resizable_panel},
        v_flex,
    },
    div, point,
    prelude::FluentBuilder as _,
    px, rems,
};

use crate::{
    actions::{AddToDictionary, CopyRichText, ReplaceMisspelling},
    analysis::{Analysis, content_hash},
    document::{LineEnding, display_name},
    format::{self, Edit},
    images, live,
    live_editor::{Hit, LiveEditor, LiveEditorEvent, Placement},
    live_inline, preview_ext,
    session::{self, DiskStamp, Recovery},
    settings::{
        DEFAULT_COLUMN_WIDTH_REMS, Layout, MIN_COLUMN_WIDTH_REMS, SyntaxColors,
        clamp_column_width_rems, parse_hex_color,
    },
    smart_edit, spell,
    themes::AppSettings,
};

/// How long typing must pause before statistics and the outline refresh.
const ANALYSIS_DEBOUNCE: Duration = Duration::from_millis(120);
/// How long typing must pause before spelling is checked again.
const SPELL_DEBOUNCE: Duration = Duration::from_millis(400);
/// How long typing must pause before unsaved changes are written aside.
const RECOVERY_DEBOUNCE: Duration = Duration::from_secs(1);
/// Estimated jumps allowed before giving up on landing a target exactly.
const MAX_EDITOR_SCROLL_ATTEMPTS: u8 = 4;
/// How much of the text outside the current paragraph fades in focus mode.
const FOCUS_FADE: f32 = 0.7;
/// Documents at or above this byte size open in protective mode (plain editor,
/// preview and syntax highlighting paused) until the user opts in.
pub const LARGE_DOC_BYTES: usize = 1024 * 1024;

/// Which pane the other one follows while scroll sync is on.
///
/// The pane under the pointer, or the editor while typing, drives: its
/// scrolling moves the other pane, and scrolling it causes (the follower's
/// programmatic moves) never feed back.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ScrollDriver {
    #[default]
    Editor,
    Preview,
}

/// A source position the editor is being scrolled to.
///
/// Lines off screen have no layout to measure, so the editor first jumps to
/// an estimate; once the line is laid out, the next pass lands on it exactly.
#[derive(Clone, Copy, Debug)]
struct EditorScrollTarget {
    /// Zero-based source line, with the fraction through it.
    line: f32,
    attempts: u8,
}

/// Something the workspace shows or acts on changed.
pub enum DocumentEvent {
    /// A message for the user, such as a failed image paste.
    Notify(SharedString),
}

/// Most undo steps kept in Live Preview.
const LIVE_UNDO_LIMIT: usize = 200;

/// A pause in typing longer than this starts a new undo step.
const LIVE_TYPING_PAUSE: Duration = Duration::from_secs(1);

/// One reversible edit in Live Preview, storing only the changed span.
#[derive(Debug, Clone, PartialEq, Eq)]
struct LiveUndoStep {
    /// Byte range in the document BEFORE the edit (where `removed` lived).
    range: Range<usize>,
    /// Text deleted from `range`.
    removed: String,
    /// Text inserted at `range.start`.
    inserted: String,
    /// Caret byte offset before / after the edit.
    caret_before: usize,
    caret_after: usize,
}

impl LiveUndoStep {
    fn is_noop(&self) -> bool {
        self.removed == self.inserted
    }

    /// `(range_in_current_doc, expected_slice, replacement, target_caret)`.
    fn replay(&self, redo: bool) -> (Range<usize>, &str, &str, usize) {
        if redo {
            (
                self.range.clone(),
                &self.removed,
                &self.inserted,
                self.caret_after,
            )
        } else {
            (
                self.range.start..self.range.start + self.inserted.len(),
                &self.inserted,
                &self.removed,
                self.caret_before,
            )
        }
    }

    /// Merge a consecutive single-character typing, backspace, or delete edit
    /// into `self` when the two edits cleanly adjoin. Returns `false` if
    /// `next` must be pushed as its own step.
    fn try_coalesce(&mut self, next: &LiveUndoStep) -> bool {
        let prev_end = self.range.start + self.inserted.len();
        // Forward typing right after the previous insertion.
        if next.removed.is_empty() && !next.inserted.is_empty() && next.range.start == prev_end {
            self.inserted.push_str(&next.inserted);
            self.caret_after = next.caret_after;
            return true;
        }
        // Backspace erasing the tail of what this burst inserted.
        if next.inserted.is_empty()
            && !next.removed.is_empty()
            && next.range.end == prev_end
            && next.range.start >= self.range.start
            && self.inserted.ends_with(&next.removed)
        {
            let new_len = self.inserted.len() - next.removed.len();
            self.inserted.truncate(new_len);
            self.caret_after = next.caret_after;
            return true;
        }
        // Consecutive backspaces deleting original text backwards.
        if self.inserted.is_empty()
            && next.inserted.is_empty()
            && !next.removed.is_empty()
            && next.range.end == self.range.start
        {
            self.range.start = next.range.start;
            self.removed.insert_str(0, &next.removed);
            self.caret_before = next.caret_before;
            self.caret_after = next.caret_after;
            return true;
        }
        // Consecutive forward deletes removing original text forwards.
        if self.inserted.is_empty()
            && next.inserted.is_empty()
            && !next.removed.is_empty()
            && next.range.start == self.range.start
        {
            self.range.end += next.removed.len();
            self.removed.push_str(&next.removed);
            self.caret_after = next.caret_after;
            return true;
        }
        false
    }

    /// Fold an IME preedit update or commit into an active undo transaction so
    /// sequences like `n -> ni -> 你` undo in a single step.
    fn try_coalesce_ime(&mut self, next: &LiveUndoStep) -> bool {
        let prev_end = self.range.start + self.inserted.len();
        if next.range.start < self.range.start || next.range.end > prev_end {
            return false;
        }
        let local_start = next.range.start - self.range.start;
        let local_end = next.range.end - self.range.start;
        if self.inserted.get(local_start..local_end) != Some(next.removed.as_str()) {
            return false;
        }
        self.inserted
            .replace_range(local_start..local_end, &next.inserted);
        self.caret_after = next.caret_after;
        true
    }
}

/// Cached Live Preview block, list, and editable index for a document snapshot.
struct LiveIndex {
    source: SharedString,
    blocks: Arc<[Range<usize>]>,
    lists: Arc<[Range<usize>]>,
    editables: Arc<[live::Editable]>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LiveListSelection {
    block: Range<usize>,
    anchor: usize,
    head: usize,
    goal_x: Option<Pixels>,
}

impl LiveListSelection {
    fn range(&self) -> Range<usize> {
        self.anchor.min(self.head)..self.anchor.max(self.head)
    }

    fn is_empty(&self) -> bool {
        self.anchor == self.head
    }
}

#[derive(Debug, Clone)]
struct PendingListDrag {
    block: Range<usize>,
    generation: u64,
    press: Point<Pixels>,
    current: Point<Pixels>,
    released: bool,
}

impl LiveIndex {
    fn matches(&self, source: &SharedString) -> bool {
        self.matches_str(source.as_ref())
    }

    fn matches_str(&self, source: &str) -> bool {
        if self.source.len() != source.len() {
            return false;
        }
        self.source.as_ptr() == source.as_ptr() || self.source.as_ref() == source
    }
}

#[derive(Debug, Clone, Copy)]
struct ColumnDrag {
    /// `-1.0` for the left edge handle, `+1.0` for the right edge handle.
    side: f32,
    start_x: Pixels,
    start_width_px: Pixels,
    pane_width: Pixels,
    current_rems: f32,
}

/// Active middle-mouse button vertical auto-scroll session.
struct AutoScroll {
    origin: Point<Pixels>,
    cursor: Point<Pixels>,
    target: ScrollDriver,
    last_tick: Instant,
    _task: Task<()>,
}

/// Vertical auto-scroll speed in pixels/second for pointer displacement `dy`
/// from the anchor point (positive scrolls down).
fn auto_scroll_velocity(dy: f32) -> f32 {
    let abs_dy = dy.abs();
    if abs_dy < 10.0 {
        return 0.0;
    }
    let excess = abs_dy - 10.0;
    let speed = (excess * 4.0 + excess * excess * 0.06).min(3000.0);
    dy.signum() * speed
}

pub struct DocumentView {
    editor: Entity<EditorState>,
    preview: Entity<TextViewState>,
    /// Parser configuration for the preview; built once so the preview can
    /// tell that it is unchanged between frames.
    markdown_extensions: gpui_kit::component::text::MarkdownExtensions,
    /// Strong roots for the preview extension cycle; dropped with the document.
    extension_roots: preview_ext::ExtensionRoots,
    /// What the preview's nested views (alerts, HTML sections) need to know
    /// about the document.
    preview_env: Arc<crate::html_block::PreviewEnv>,

    /// Live Preview: the editor standing in for what's being edited, what
    /// that is, and what the preview knows of it.
    live_editor: Entity<LiveEditor>,
    live_editable: Option<live::Editable>,
    live_state: Arc<live::LiveState>,
    /// Set while the editor in place is filled from the document, so the
    /// change isn't written back.
    live_filling: bool,
    /// Changed to have the preview parse again when what's edited moves.
    parser_revision: u64,
    /// Incremental edits in Live Preview, to undo and redo without storing
    /// full document snapshots.
    live_undo: Vec<LiveUndoStep>,
    live_redo: Vec<LiveUndoStep>,
    /// Cached block/editable parse for the latest Live Preview source.
    live_index: Option<LiveIndex>,
    /// When typing last happened, and where, to make one undo step of it.
    live_typing: Option<(Instant, usize)>,
    /// Where the last left button press in Live Preview landed.
    live_press: Option<Point<Pixels>>,
    /// Top-level list block containing the current left-button press, if any.
    live_press_list_block: Option<Range<usize>>,
    /// Active cross-item editable selection inside a single top-level list.
    live_list_selection: Option<LiveListSelection>,
    /// True while dragging to extend `live_list_selection`.
    live_list_dragging: bool,
    /// Deferred drag that began on a rendered (not-yet-focused) list block.
    pending_list_drag: Option<PendingListDrag>,
    /// True while an IME composition started from a cross-item replacement is
    /// still open so all preedit updates fold into one undo step.
    live_ime_undo_open: bool,

    path: Option<PathBuf>,
    line_ending: LineEnding,
    /// The text last read from or written to disk.
    saved_hash: u64,
    dirty: bool,
    /// The file as last read or written, to notice other programs' changes.
    disk: Option<DiskStamp>,
    /// The current source, shared with the preview and background analysis.
    source: SharedString,
    revision: usize,
    analysis: Arc<Analysis>,
    analysis_task: Option<Task<()>>,
    /// True when `self.analysis.syntax_spans` was computed for the current revision.
    analysis_has_syntax: bool,
    /// True when the in-flight `analysis_task` requested `syntax_spans`.
    analysis_task_wants_syntax: bool,
    /// A heading to show once the outline is known, from following a link.
    pending_anchor: Option<String>,

    recovery_id: String,
    recovery_written: bool,
    recovery_task: Option<Task<()>>,

    misspellings: Arc<Vec<spell::Misspelling>>,
    spell_task: Option<Task<()>>,
    /// Spelling was checked with this dictionary at this revision.
    spell_checked: Option<(usize, String)>,

    /// The caret as of the editor's last change, for code that runs while
    /// the editor is busy (its context menu).
    last_cursor: usize,
    focus_decorations: Option<TextDecorationCollection>,
    /// The paragraph left undimmed in focus mode.
    focus_block: Option<Range<usize>>,
    /// Markdown syntax color decorations in the plain editor.
    syntax_decorations: Option<TextDecorationCollection>,
    /// Last `(revision, colors)` applied to `syntax_decorations`.
    syntax_applied: Option<(usize, SyntaxColors)>,
    /// Last `math_overflow` mode applied to the preview.
    math_overflow_applied: crate::settings::MathOverflow,
    /// Preview block briefly highlighted after jumping via Outline:
    /// `(block_ix, token, opacity)`.
    heading_flash: Option<(usize, u64, f32)>,
    heading_flash_seq: u64,
    heading_flash_task: Option<Task<()>>,

    scroll_driver: ScrollDriver,
    /// Editor scroll position the preview was last aligned with.
    synced_editor_scroll: Option<(usize, Pixels)>,
    /// Preview scroll position the editor was last aligned with.
    synced_preview_scroll: Option<ListOffset>,
    editor_scroll_target: Option<EditorScrollTarget>,
    /// Row count of the preview when it was last aligned.
    synced_preview_rows: usize,
    /// In Live Preview, the text the preview last rendered and its
    /// top-level blocks.
    live_rows: Option<(SharedString, Arc<[Range<usize>]>)>,
    /// Measured widths used to center the text column.
    editor_width: Pixels,
    preview_width: Pixels,
    /// In-flight symmetric text-column width drag (persisted on mouse release).
    column_drag: Option<ColumnDrag>,
    /// Active middle-mouse vertical auto-scroll state.
    auto_scroll: Option<AutoScroll>,
    /// Last painted window-coordinate origin of this view's outer container.
    container_origin: Point<Pixels>,
    /// Lazily initialized read-only find bar for Preview and Live Preview modes.
    preview_find: Option<find::PreviewFind>,
    /// True while this tab is inactive in the background (preview, highlighter,
    /// and render caches are released).
    hibernated: bool,
    /// True when `self.source.len() >= LARGE_DOC_BYTES`.
    large_mode: bool,
    /// True after the user explicitly opts in to rendering preview and syntax
    /// highlighting on a large document.
    force_preview_for_large: bool,
    /// True when `self.preview` currently holds `""` or stale text vs `self.source`.
    preview_stale: bool,
    /// Whether `self.editor` currently has the `"markdown"` Tree-sitter highlighter.
    editor_highlighted: bool,
    /// Saved preview scroll position preserved across hibernate/wake and
    /// Editor-only layout switches.
    saved_preview_scroll: Option<ListOffset>,
    last_layout: Layout,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<DocumentEvent> for DocumentView {}

impl DocumentView {
    /// A document showing `text`, saved at `path` when it has one.
    pub fn new(
        text: String,
        path: Option<PathBuf>,
        line_ending: LineEnding,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_with_active(text, path, line_ending, true, window, cx)
    }

    /// A document showing `text`, saved at `path` when it has one. When
    /// `active` is `false`, heavy preview parsing and the Tree-sitter
    /// highlighter are skipped so background tabs stay hibernated.
    pub fn new_with_active(
        text: String,
        path: Option<PathBuf>,
        line_ending: LineEnding,
        active: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let settings = AppSettings::get(cx).clone();
        let large_mode = text.len() >= LARGE_DOC_BYTES;
        let editor_highlighted = active && Self::shows_editor(cx) && !large_mode;
        let editor = cx.new(|cx| {
            let state = EditorState::new(window, cx)
                .line_number(settings.line_numbers)
                .soft_wrap(settings.soft_wrap)
                .tab_size(TabSize {
                    tab_size: 2,
                    hard_tabs: false,
                })
                .indent_guides(false)
                .searchable(true)
                .placeholder(tr!("editor.placeholder"));
            if editor_highlighted {
                state.language("markdown")
            } else {
                state
            }
        });
        let preview = cx.new(|cx| TextViewState::markdown("", cx));

        let subscriptions = vec![
            cx.subscribe_in(&editor, window, |this, _, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    this.on_text_changed(true, cx);
                }
            }),
            // The editor notifies when it scrolls or its caret moves.
            cx.observe(&editor, |this, editor, cx| {
                this.last_cursor = editor.read(cx).cursor();
                this.sync_preview(false, cx);
                this.update_focus_dimming(cx);
            }),
            // A re-parse can rebuild the preview's rows, which resets its
            // scroll position; realign once the new rows exist.
            cx.observe(&preview, |this, preview, cx| {
                if this.hibernated || this.preview_stale {
                    return;
                }
                this.keep_live_rows(&preview, cx);
                let rows = preview.read(cx).list_state().item_count();
                if rows > 0 && this.restore_saved_preview_scroll(&preview, cx) {
                    cx.notify();
                } else if rows != this.synced_preview_rows {
                    this.sync_preview(true, cx);
                }
                this.refresh_preview_find_on_preview_change(&preview, cx);
            }),
            cx.observe_global::<Theme>(|this, cx| {
                this.refresh_preview_find_theme(cx);
            }),
            cx.observe_global_in::<AppSettings>(window, |this, window, cx| {
                this.apply_settings(window, cx);
                this.sync_preview(true, cx);
                cx.notify();
            }),
        ];

        let live_editor = cx.new(LiveEditor::new);
        live::register_editor(preview.entity_id(), &live_editor, cx);
        let mut subscriptions = subscriptions;
        subscriptions.push(cx.subscribe_in(
            &live_editor,
            window,
            |this, _, event: &LiveEditorEvent, window, cx| match event {
                LiveEditorEvent::Changed => this.live_changed(window, cx),
                LiveEditorEvent::Activate(offset) => {
                    let offset = *offset;
                    this.live_open_at(offset, window, cx);
                }
                LiveEditorEvent::Table { change, focus } => {
                    let (change, focus) = (change.clone(), *focus);
                    this.live_table_change(change, focus, window, cx);
                }
                LiveEditorEvent::ReplaceListSelection {
                    text,
                    mark,
                    mark_selected,
                } => {
                    let (text, mark, mark_selected) = (text.clone(), *mark, mark_selected.clone());
                    this.live_replace_list_selection(text, mark, mark_selected, window, cx);
                }
            },
        ));

        let preview_env = Arc::new(crate::html_block::PreviewEnv::default());
        let live_state = Arc::new(live::LiveState::default());
        let (markdown_extensions, math_cache, extension_roots) =
            preview_ext::markdown_extensions(&preview, &preview_env, &live_state);
        live_editor.update(cx, |editor, _| {
            editor.set_extensions(markdown_extensions.clone());
            editor.set_math_cache(math_cache);
        });
        let mut this = Self {
            editor,
            markdown_extensions,
            extension_roots,
            preview_env,
            live_editor,
            live_editable: None,
            live_state,
            live_filling: false,
            parser_revision: 0,
            live_undo: Vec::new(),
            live_redo: Vec::new(),
            live_index: None,
            live_typing: None,
            live_press: None,
            live_press_list_block: None,
            live_list_selection: None,
            live_list_dragging: false,
            pending_list_drag: None,
            live_ime_undo_open: false,
            preview,
            path: None,
            line_ending: LineEnding::Lf,
            saved_hash: content_hash(""),
            dirty: false,
            disk: None,
            source: SharedString::default(),
            revision: 0,
            analysis: Arc::default(),
            analysis_task: None,
            analysis_has_syntax: false,
            analysis_task_wants_syntax: false,
            pending_anchor: None,
            recovery_id: session::new_recovery_id(),
            recovery_written: false,
            recovery_task: None,
            misspellings: Arc::default(),
            spell_task: None,
            spell_checked: None,
            last_cursor: 0,
            focus_decorations: None,
            focus_block: None,
            syntax_decorations: None,
            syntax_applied: None,
            math_overflow_applied: settings.math_overflow,
            heading_flash: None,
            heading_flash_seq: 0,
            heading_flash_task: None,
            scroll_driver: ScrollDriver::Editor,
            synced_editor_scroll: None,
            synced_preview_scroll: None,
            editor_scroll_target: None,
            synced_preview_rows: 0,
            live_rows: None,
            editor_width: px(0.),
            preview_width: px(0.),
            column_drag: None,
            auto_scroll: None,
            container_origin: point(px(0.), px(0.)),
            preview_find: None,
            hibernated: !active,
            large_mode,
            force_preview_for_large: false,
            preview_stale: true,
            editor_highlighted,
            saved_preview_scroll: None,
            last_layout: if settings.focus_mode {
                Layout::Editor
            } else {
                settings.layout
            },
            _subscriptions: subscriptions,
        };
        this.load_text(text, path, line_ending, window, cx);
        this
    }

    // ---------------------------------------------------------------------
    // State

    pub fn editor(&self) -> &Entity<EditorState> {
        &self.editor
    }

    pub fn path(&self) -> Option<&PathBuf> {
        self.path.as_ref()
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    pub fn source(&self) -> &SharedString {
        &self.source
    }

    pub fn revision(&self) -> u64 {
        self.revision as u64
    }

    /// Open Find (or Replace when `replace` is true) for the active view mode.
    pub fn find(&mut self, replace: bool, window: &mut Window, cx: &mut Context<Self>) {
        if Self::shows_editor(cx) || self.is_large_protected() {
            if self.is_split(cx) && !self.is_large_protected() {
                self.set_scroll_driver(ScrollDriver::Editor);
            }
            self.editor
                .update(cx, |editor, cx| editor.open_search(replace, cx));
            return;
        }
        if replace {
            cx.emit(DocumentEvent::Notify(tr!("find.replace_unavailable")));
            return;
        }
        let mode = if Self::is_live(cx) {
            find::FindMode::Live
        } else {
            find::FindMode::Preview
        };
        let prefill = self.preview_find_prefill(cx);
        if self.preview_find.is_none() {
            let input =
                cx.new(|cx| InputState::new(window, cx).placeholder(tr!("find.placeholder")));
            let subscription = cx.subscribe_in(
                &input,
                window,
                |this, _, event: &InputEvent, _, cx| match event {
                    InputEvent::Change => this.on_preview_find_changed(cx),
                    InputEvent::PressEnter { shift, .. } => {
                        this.step_preview_find(!shift, cx);
                    }
                    _ => {}
                },
            );
            self.preview_find = Some(find::PreviewFind::new(input, mode, subscription));
        }
        if let Some(find) = self.preview_find.as_mut() {
            find.open_with(mode, prefill.as_deref(), window, cx);
        }
        self.apply_preview_find(true, cx);
        cx.notify();
    }

    fn preview_find_prefill(&self, cx: &App) -> Option<String> {
        let candidate = if Self::is_live(cx) {
            self.live_list_range()
                .and_then(|range| self.source.get(range).map(str::to_string))
                .or_else(|| {
                    if self.live_editable.is_some() {
                        let editor = self.live_editor.read(cx);
                        let range = editor.selected_range();
                        editor
                            .value()
                            .get(range)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                    } else {
                        None
                    }
                })
                .or_else(|| {
                    let selected = self.preview.read(cx).selected_text();
                    (!selected.is_empty()).then_some(selected)
                })
        } else {
            let selected = self.preview.read(cx).selected_text();
            (!selected.is_empty()).then_some(selected)
        };
        candidate.as_deref().and_then(find::sanitize_prefill)
    }

    fn on_preview_find_changed(&mut self, cx: &mut Context<Self>) {
        let Some(find) = self.preview_find.as_mut() else {
            return;
        };
        if !find.open {
            return;
        }
        let query = find.input.read(cx).value();
        find.state.set_query(&query);
        self.apply_preview_find(true, cx);
        cx.notify();
    }

    fn step_preview_find(&mut self, forward: bool, cx: &mut Context<Self>) {
        let Some(find) = self.preview_find.as_mut() else {
            return;
        };
        if !find.open {
            return;
        }
        find.state.step(forward);
        self.apply_preview_find(true, cx);
        cx.notify();
    }

    fn close_preview_find(
        &mut self,
        restore_focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(find) = self.preview_find.as_mut() {
            if !find.open {
                return;
            }
            find.close();
        } else {
            return;
        }
        self.preview
            .update(cx, |preview, cx| preview.clear_range_highlights(cx));
        if restore_focus {
            let target = if Self::is_live(cx) && self.live_editor_is_mounted(cx) {
                self.live_editor.focus_handle(cx)
            } else {
                self.preview.read(cx).focus_handle().clone()
            };
            target.focus(window, cx);
        }
        cx.notify();
    }

    fn live_editor_is_mounted(&mut self, cx: &App) -> bool {
        if self.source.trim().is_empty() {
            return true;
        }
        if self.live_editable.is_none() {
            return false;
        }
        let Some(focus) = self.live_state.focus() else {
            return false;
        };
        let source = self.source.clone();
        let (blocks, _) = self.live_index_for(&source);
        let Some(block_ix) = find::block_index_for_offset(&blocks, focus.start) else {
            return false;
        };
        self.preview
            .read(cx)
            .list_state()
            .bounds_for_item(block_ix)
            .is_some()
    }

    fn refresh_preview_find_on_preview_change(
        &mut self,
        preview: &Entity<TextViewState>,
        cx: &mut Context<Self>,
    ) {
        let should_refresh = self.preview_find.as_ref().is_some_and(|find| {
            if !find.open {
                return false;
            }
            let rendered = preview.read(cx).rendered_text();
            find.last_rendered.as_ref() != Some(&rendered)
        });
        if should_refresh {
            self.apply_preview_find(false, cx);
            cx.notify();
        }
    }

    fn refresh_preview_find_theme(&mut self, cx: &mut Context<Self>) {
        let colors = find::highlight_colors(cx);
        let should_refresh = self
            .preview_find
            .as_ref()
            .is_some_and(|find| find.open && find.last_colors != Some(colors));
        if should_refresh {
            self.apply_preview_find(false, cx);
            cx.notify();
        }
    }

    fn apply_preview_find(&mut self, reveal: bool, cx: &mut Context<Self>) {
        let colors @ (all_bg, active_bg) = find::highlight_colors(cx);
        let mode = if Self::is_live(cx) {
            find::FindMode::Live
        } else {
            find::FindMode::Preview
        };
        let rendered = self.preview.read(cx).rendered_text();
        let source = self.source.clone();

        enum FollowUp {
            Preview {
                highlights: Vec<RangeHighlight>,
                reveal: Option<Range<usize>>,
            },
            Clear,
            LiveHighlight {
                range: Range<usize>,
                reveal: bool,
            },
            LiveBlock {
                offset: usize,
            },
        }

        let follow_up = 'follow_up: {
            let Some(find) = self.preview_find.as_mut() else {
                return;
            };
            if !find.open {
                return;
            }
            if find.state.set_mode(mode) {
                find.last_rendered = None;
                find.last_source = None;
            }
            find.last_colors = Some(colors);
            match mode {
                find::FindMode::Preview => {
                    if find.last_rendered.as_ref() != Some(&rendered) || !find.state.has_text() {
                        find.state.sync_text(rendered.as_str());
                        find.last_rendered = Some(rendered.clone());
                    }
                    find.last_source = None;
                    find.snippet = None;
                    if find.state.query().is_empty() || find.state.is_empty() {
                        FollowUp::Clear
                    } else {
                        let ranges = find.state.matched_ranges();
                        let current = find.state.current_match();
                        let current_ix = current.as_ref().map(|(ix, _, _)| *ix);
                        let mut highlights = Vec::with_capacity(ranges.len());
                        for (ix, range) in ranges.iter().enumerate() {
                            if Some(ix) != current_ix {
                                highlights.push(RangeHighlight::new(range.clone(), all_bg));
                            }
                        }
                        let active_range = current.map(|(_, _, range)| range);
                        if let Some(range) = &active_range {
                            highlights.push(RangeHighlight::new(range.clone(), active_bg));
                        }
                        FollowUp::Preview {
                            highlights,
                            reveal: reveal.then_some(active_range).flatten(),
                        }
                    }
                }
                find::FindMode::Live => {
                    find.last_rendered = Some(rendered.clone());
                    let source_changed = find.last_source.as_ref().is_none_or(|prev| {
                        prev.len() != source.len() || prev.as_ref() != source.as_ref()
                    });
                    if source_changed || !find.state.has_text() {
                        find.state.sync_text(source.as_ref());
                        find.last_source = Some(source.clone());
                    }
                    let Some((_, _, active_range)) = find.state.current_match() else {
                        find.snippet = None;
                        break 'follow_up FollowUp::Clear;
                    };
                    let in_live_focus = self.live_state.focus().as_ref().is_some_and(|block| {
                        active_range.start < block.end && active_range.end > block.start
                    }) || self.live_editable.as_ref().is_some_and(|editable| {
                        active_range.start < editable.range.end
                            && active_range.end > editable.range.start
                    });
                    let mapped = (!in_live_focus && rendered.source() == source.as_ref())
                        .then(|| rendered.range_for_source(active_range.clone()))
                        .flatten();
                    if let Some(mapped) = mapped {
                        find.snippet = None;
                        FollowUp::LiveHighlight {
                            range: mapped,
                            reveal,
                        }
                    } else {
                        find.snippet = Some(find::context_snippet(
                            &source,
                            &active_range,
                            find::SNIPPET_RADIUS_CHARS,
                        ));
                        if reveal {
                            FollowUp::LiveBlock {
                                offset: active_range.start,
                            }
                        } else {
                            FollowUp::Clear
                        }
                    }
                }
            }
        };

        match follow_up {
            FollowUp::Clear => {
                self.preview
                    .update(cx, |preview, cx| preview.clear_range_highlights(cx));
            }
            FollowUp::Preview { highlights, reveal } => {
                self.preview.update(cx, |preview, cx| {
                    let _ = preview.set_range_highlights(highlights, cx);
                    if let Some(range) = reveal {
                        let _ = preview.reveal_range(range, cx);
                    }
                });
            }
            FollowUp::LiveHighlight { range, reveal } => {
                self.preview.update(cx, |preview, cx| {
                    let _ = preview
                        .set_range_highlights([RangeHighlight::new(range.clone(), active_bg)], cx);
                    if reveal {
                        let _ = preview.reveal_range(range, cx);
                    }
                });
            }
            FollowUp::LiveBlock { offset } => {
                self.preview
                    .update(cx, |preview, cx| preview.clear_range_highlights(cx));
                if !source.trim().is_empty() {
                    let (blocks, _) = self.live_index_for(&source);
                    if let Some(block) = find::block_index_for_offset(&blocks, offset) {
                        self.preview.update(cx, |preview, cx| {
                            preview.list_state().scroll_to_reveal_item(block);
                            cx.notify();
                        });
                        self.flash_heading_block(block, cx);
                    }
                }
            }
        }
    }

    pub fn analysis(&self) -> &Arc<Analysis> {
        &self.analysis
    }

    pub fn line_ending(&self) -> LineEnding {
        self.line_ending
    }

    pub fn disk_stamp(&self) -> Option<DiskStamp> {
        self.disk
    }

    pub fn saved_hash(&self) -> u64 {
        self.saved_hash
    }

    pub fn recovery_id(&self) -> Option<&str> {
        self.recovery_written.then_some(self.recovery_id.as_str())
    }

    pub fn name(&self) -> String {
        display_name(self.path.as_ref())
    }

    fn clear_preview_find_caches(&mut self) {
        if let Some(find) = self.preview_find.as_mut() {
            if !find.open {
                find.close();
            } else {
                find.last_rendered = None;
                find.last_source = None;
                find.last_colors = None;
                find.snippet = None;
                find.state.clear_snapshot();
            }
        }
    }

    pub(crate) fn is_large_protected(&self) -> bool {
        self.large_mode && !self.force_preview_for_large
    }

    fn preview_allowed(&self, cx: &App) -> bool {
        !self.hibernated && Self::shows_preview(cx) && !self.is_large_protected()
    }

    fn highlighter_allowed(&self, cx: &App) -> bool {
        !self.hibernated && Self::shows_editor(cx) && !self.is_large_protected()
    }

    pub(crate) fn enable_large_preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.force_preview_for_large {
            return;
        }
        self.force_preview_for_large = true;
        self.sync_editor_highlighter(cx);
        self.sync_preview_content(cx);
        self.schedule_analysis(false, cx);
        if !self.hibernated && Self::is_live(cx) && self.live_editable.is_none() {
            let caret = self.editor.read(cx).cursor();
            self.live_open_at(caret, window, cx);
        }
        cx.notify();
    }

    fn clear_live_state_for_large(&mut self, cx: &mut Context<Self>) {
        self.live_editor.update(cx, |editor, cx| {
            editor.set_list_selection(None, cx);
            editor.stop_blink(cx);
        });
        if let Some(editable) = self.live_editable.take() {
            let caret = editable.range.start + self.live_editor.read(cx).cursor();
            self.editor.update(cx, |editor, cx| {
                editor.set_selected_range(caret..caret, cx);
            });
        }
        self.live_index = None;
        self.live_rows = None;
        self.live_typing = None;
        self.live_ime_undo_open = false;
        self.live_press_list_block = None;
        self.live_list_selection = None;
        self.live_list_dragging = false;
        self.pending_list_drag = None;
        self.live_state.set_list_selection(None);
        self.live_state.set(None);
        self.live_state.set_focus(None);
    }

    fn sync_editor_highlighter(&mut self, cx: &mut Context<Self>) {
        let want = self.highlighter_allowed(cx);
        if want && !self.editor_highlighted {
            self.editor
                .update(cx, |editor, cx| editor.set_highlighter("markdown", cx));
            self.editor_highlighted = true;
        } else if !want && self.editor_highlighted {
            self.editor
                .update(cx, |editor, cx| editor.set_highlighter("", cx));
            self.editor_highlighted = false;
        }
        if !want {
            if let Some(decorations) = self.syntax_decorations.take() {
                decorations.clear(cx);
            }
            self.syntax_applied = None;
        }
    }

    fn restore_saved_preview_scroll(
        &mut self,
        preview: &Entity<TextViewState>,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(saved) = self.saved_preview_scroll else {
            return false;
        };
        let list = preview.read(cx).list_state();
        let rows = list.item_count();
        if rows == 0 {
            return false;
        }
        self.saved_preview_scroll = None;
        let clamped = if saved.item_ix < rows {
            saved
        } else {
            ListOffset {
                item_ix: rows - 1,
                offset_in_item: px(0.),
            }
        };
        list.scroll_to(clamped);
        self.synced_preview_rows = rows;
        self.synced_preview_scroll = Some(list.logical_scroll_top());
        true
    }

    fn sync_preview_content(&mut self, cx: &mut Context<Self>) {
        let want = self.preview_allowed(cx);
        if want {
            if !self.preview_stale {
                return;
            }
            self.preview_stale = false;
            let source = self.source.clone();
            self.preview
                .update(cx, |preview, cx| preview.set_text(&source, cx));
            if source.is_empty() {
                self.saved_preview_scroll = None;
                self.synced_preview_rows = 0;
            } else {
                let preview = self.preview.clone();
                if self.restore_saved_preview_scroll(&preview, cx) {
                    cx.notify();
                }
            }
        } else if !self.preview_stale {
            let list = self.preview.read(cx).list_state();
            if list.item_count() > 0 {
                self.saved_preview_scroll = Some(list.logical_scroll_top());
            }
            self.preview_stale = true;
            self.live_rows = None;
            self.synced_preview_rows = 0;
            self.preview.update(cx, |preview, cx| {
                preview.clear_range_highlights(cx);
                preview.set_text("", cx);
            });
        }
    }

    /// Switch this tab between active (hydrated for the current layout) and
    /// background/hibernated (heavy preview, Tree-sitter highlighter, live
    /// index, find snapshots, and render caches released).
    pub fn set_active(&mut self, active: bool, window: &mut Window, cx: &mut Context<Self>) {
        if active {
            if !self.hibernated {
                self.sync_editor_highlighter(cx);
                self.sync_preview_content(cx);
                return;
            }
            self.hibernated = false;
            self.sync_editor_highlighter(cx);
            self.sync_preview_content(cx);
            self.update_syntax_highlighting(cx);
            self.update_focus_dimming(cx);
            self.schedule_spell_check(true, cx);
            if self.preview_find.as_ref().is_some_and(|find| find.open) {
                if Self::shows_editor(cx) {
                    self.close_preview_find(false, window, cx);
                } else {
                    self.apply_preview_find(false, cx);
                }
            }
            crate::typst_world::mem_log(format_args!("[doc_wake] name={}", self.name()));
            cx.notify();
            return;
        }
        if self.hibernated {
            return;
        }
        self.stop_auto_scroll(cx);
        self.column_drag = None;
        self.live_editor.update(cx, |editor, cx| {
            editor.set_list_selection(None, cx);
            editor.stop_blink(cx);
        });
        if let Some(editable) = self.live_editable.take() {
            let caret = editable.range.start + self.live_editor.read(cx).cursor();
            self.editor.update(cx, |editor, cx| {
                editor.set_selected_range(caret..caret, cx);
                editor.set_auto_close(true, window, cx);
            });
        }
        self.live_index = None;
        self.live_rows = None;
        self.live_typing = None;
        self.live_ime_undo_open = false;
        self.live_press_list_block = None;
        self.live_list_selection = None;
        self.live_list_dragging = false;
        self.pending_list_drag = None;
        self.live_state.set_list_selection(None);
        self.live_state.set(None);
        self.live_state.set_focus(None);
        self.hibernated = true;
        self.sync_preview_content(cx);
        self.sync_editor_highlighter(cx);
        self.extension_roots.release_caches(Some(window), cx);
        self.preview_env.release_local_images(Some(window), cx);
        self.clear_preview_find_caches();
        if !self.analysis.syntax_spans.is_empty() {
            self.analysis = Arc::new(Analysis {
                stats: self.analysis.stats,
                blocks: self.analysis.blocks.clone(),
                outline: self.analysis.outline.clone(),
                syntax_spans: Vec::new(),
                content_hash: self.analysis.content_hash,
            });
        }
        self.analysis_has_syntax = false;
        self.analysis_task_wants_syntax = false;
        self.heading_flash = None;
        self.heading_flash_task = None;
        crate::typst_world::mem_log(format_args!("[doc_hibernate] name={}", self.name()));
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn is_hibernated(&self) -> bool {
        self.hibernated
    }

    #[cfg(test)]
    pub(crate) fn is_preview_stale(&self) -> bool {
        self.preview_stale
    }

    #[cfg(test)]
    pub(crate) fn is_editor_highlighted(&self) -> bool {
        self.editor_highlighted
    }

    #[cfg(test)]
    pub(crate) fn preview_text(&self, cx: &App) -> String {
        self.preview.read(cx).rendered_text().source().to_string()
    }

    #[cfg(test)]
    pub(crate) fn has_syntax_decorations(&self) -> bool {
        self.analysis_has_syntax
            && self.syntax_decorations.is_some()
            && !self.analysis.syntax_spans.is_empty()
    }

    #[cfg(test)]
    pub(crate) fn scroll_preview_to_item(&self, ix: usize, cx: &mut App) {
        self.preview.update(cx, |preview, _| {
            preview.list_state().scroll_to(gpui_kit::ListOffset {
                item_ix: ix,
                offset_in_item: px(0.),
            });
        });
    }

    #[cfg(test)]
    pub(crate) fn preview_scroll_top(&self, cx: &App) -> gpui_kit::ListOffset {
        self.preview.read(cx).list_state().logical_scroll_top()
    }

    #[cfg(test)]
    pub(crate) fn has_live_editable(&self) -> bool {
        self.live_editable.is_some()
    }

    /// Release extension cycle roots and retained find snapshots before the
    /// document is dropped.
    pub fn release_caches(&mut self, mut window: Option<&mut Window>, cx: &mut App) {
        self.auto_scroll = None;
        self.extension_roots
            .release_caches(window.as_deref_mut(), cx);
        self.preview_env.release_local_images(window, cx);
        self.clear_preview_find_caches();
        crate::typst_world::mem_log(format_args!("[doc_release] name={}", self.name()));
    }

    pub fn dir(&self) -> Option<PathBuf> {
        self.path
            .as_ref()
            .and_then(|path| path.parent())
            .map(Path::to_path_buf)
    }

    /// An untitled document nobody has typed into, which opening a file may
    /// replace without asking.
    pub fn is_blank(&self) -> bool {
        self.path.is_none() && !self.dirty
    }

    pub fn cursor(&self, cx: &App) -> usize {
        self.editor.read(cx).cursor()
    }

    pub fn set_cursor(&mut self, offset: usize, window: &mut Window, cx: &mut Context<Self>) {
        let offset = self.editor.update(cx, |editor, cx| {
            let offset = floor_char_boundary(&editor.value(), offset);
            editor.set_selected_range(offset..offset, cx);
            let position = editor.text().offset_to_position(offset);
            editor.set_cursor_position(position, window, cx);
            offset
        });
        if !self.hibernated && !self.is_large_protected() && self.live_editable.is_some() {
            self.live_open_at(offset, window, cx);
        }
    }

    /// Replace the document with `text` read from `path`.
    fn load_text(
        &mut self,
        text: String,
        path: Option<PathBuf>,
        line_ending: LineEnding,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.saved_hash = content_hash(&text);
        self.disk = path.as_deref().and_then(DiskStamp::of);
        self.path = path;
        self.line_ending = line_ending;
        self.dirty = false;
        self.force_preview_for_large = false;
        self.large_mode = text.len() >= LARGE_DOC_BYTES;
        self.synced_editor_scroll = None;
        self.editor
            .update(cx, |editor, cx| editor.set_value(text, window, cx));
        // `set_value` does not emit a change event.
        self.on_text_changed(false, cx);
        self.dirty = false;
        self.live_reopen(window, cx);
    }

    /// The whole text was replaced: in Live Preview, edit the block at the
    /// caret afresh, without undo steps for text that isn't the same.
    fn live_reopen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.is_large_protected() && self.live_editable.is_some() {
            self.live_undo.clear();
            self.live_redo.clear();
            let caret = self.editor.read(cx).cursor();
            self.live_open_at(caret, window, cx);
        }
    }

    /// Restore unsaved text recovered after a crash; it stays unsaved.
    pub fn restore_unsaved(
        &mut self,
        id: String,
        recovery: Recovery,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let saved = recovery
            .path
            .as_deref()
            .and_then(|path| crate::document::load(path).ok());
        self.path = recovery.path;
        self.disk = self.path.as_deref().and_then(DiskStamp::of);
        self.line_ending = if recovery.crlf {
            LineEnding::CrLf
        } else {
            LineEnding::Lf
        };
        self.saved_hash = saved.map_or(content_hash(""), |saved| content_hash(&saved.text));
        self.recovery_id = id;
        self.recovery_written = true;
        self.editor
            .update(cx, |editor, cx| editor.set_value(recovery.text, window, cx));
        self.on_text_changed(false, cx);
        self.live_reopen(window, cx);
    }

    /// Show `text`, which another program saved to the document's file,
    /// keeping the caret where it was.
    pub fn reload(
        &mut self,
        text: String,
        line_ending: LineEnding,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let cursor = self.cursor(cx);
        let path = self.path.clone();
        self.load_text(text, path, line_ending, window, cx);
        self.set_cursor(cursor, window, cx);
        self.live_reopen(window, cx);
        self.discard_recovery();
    }

    /// Accept the file on disk as it is now without reloading it.
    pub fn set_disk_stamp(&mut self, stamp: Option<DiskStamp>) {
        self.disk = stamp;
    }

    /// The file was deleted or moved away: the text only exists here now.
    pub fn mark_missing(&mut self, cx: &mut Context<Self>) {
        self.disk = None;
        self.saved_hash = content_hash("\u{0}missing");
        self.dirty = true;
        self.schedule_recovery(cx);
        cx.notify();
    }

    fn on_text_changed(&mut self, debounce: bool, cx: &mut Context<Self>) {
        let source = self.editor.read(cx).value();
        self.large_mode = source.len() >= LARGE_DOC_BYTES;
        if self.is_large_protected() {
            if self.live_editable.is_some() || self.live_index.is_some() || self.live_rows.is_some()
            {
                self.clear_live_state_for_large(cx);
            }
            if !self.preview_stale {
                self.sync_preview_content(cx);
            }
            if self.editor_highlighted || self.syntax_decorations.is_some() {
                self.sync_editor_highlighter(cx);
            }
        } else {
            if !self.editor_highlighted && self.highlighter_allowed(cx) {
                self.sync_editor_highlighter(cx);
            }
            if self.preview_allowed(cx) {
                self.preview
                    .update(cx, |preview, cx| preview.set_text(&source, cx));
                self.preview_stale = false;
            } else {
                self.preview_stale = true;
            }
        }
        self.source = source;
        // Assume an edit until the analysis can tell the text matches disk.
        self.dirty = true;
        self.set_scroll_driver(ScrollDriver::Editor);
        self.revision += 1;
        self.focus_block = None;
        if !self.hibernated
            && !self.is_large_protected()
            && self.preview_find.as_ref().is_some_and(|find| find.open)
            && Self::is_live(cx)
        {
            self.apply_preview_find(false, cx);
        }
        self.schedule_analysis(debounce, cx);
        cx.notify();
    }

    /// Recompute statistics, the outline and the block index off the UI
    /// thread once typing pauses. Stale results are discarded.
    fn schedule_analysis(&mut self, debounce: bool, cx: &mut Context<Self>) {
        let revision = self.revision;
        let source = self.source.clone();
        let large_protected = self.is_large_protected();
        let include_syntax = !large_protected
            && !self.hibernated
            && Self::shows_editor(cx)
            && AppSettings::get(cx).syntax_colors.enabled;
        let include_live = !large_protected && !self.hibernated && Self::is_live(cx);
        self.analysis_task_wants_syntax = include_syntax;
        self.analysis_task = Some(cx.spawn(async move |this, cx| {
            if debounce {
                cx.background_executor().timer(ANALYSIS_DEBOUNCE).await;
            }
            let live_source = source.clone();
            let (analysis, live_parts) = cx
                .background_executor()
                .spawn(async move {
                    if large_protected {
                        (Analysis::of_large(&source), None)
                    } else {
                        Analysis::of_and_live(&source, include_syntax, include_live)
                    }
                })
                .await;
            _ = this.update(cx, |this, cx| {
                if this.revision != revision {
                    return;
                }
                this.dirty = analysis.content_hash != this.saved_hash;
                this.analysis = Arc::new(analysis);
                this.analysis_has_syntax = include_syntax;
                this.analysis_task = None;
                this.analysis_task_wants_syntax = false;
                if !this.hibernated
                    && include_live
                    && let Some((blocks, lists, editables)) = live_parts
                {
                    this.live_index = Some(LiveIndex {
                        source: live_source,
                        blocks: Arc::from(blocks),
                        lists: Arc::from(lists),
                        editables: Arc::from(editables),
                    });
                }
                if this.dirty {
                    this.schedule_recovery(cx);
                } else {
                    this.discard_recovery();
                }
                if !this.hibernated {
                    this.schedule_spell_check(true, cx);
                    this.update_syntax_highlighting(cx);
                    this.sync_preview(true, cx);
                }
                cx.notify();
            });
        }));
    }

    // ---------------------------------------------------------------------
    // Saving and recovery

    /// The file was renamed or moved to `path` (from the file sidebar).
    pub fn moved_to(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.disk = DiskStamp::of(&path);
        self.path = Some(path);
        cx.notify();
    }

    /// Write the current text to `path`, which becomes the document's.
    pub fn write_to(&mut self, path: &Path, cx: &mut Context<Self>) -> std::io::Result<()> {
        let text = self.editor.read(cx).value();
        crate::document::save(path, &text, self.line_ending)?;
        self.saved_hash = content_hash(&text);
        self.dirty = self.source.as_ref() != text.as_ref();
        self.path = Some(path.to_path_buf());
        self.disk = DiskStamp::of(path);
        if !self.dirty {
            self.discard_recovery();
        }
        cx.notify();
        Ok(())
    }

    /// Write unsaved changes aside once typing pauses, so a crash can't lose
    /// them.
    fn schedule_recovery(&mut self, cx: &mut Context<Self>) {
        let revision = self.revision;
        self.recovery_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(RECOVERY_DEBOUNCE).await;
            let Ok(Some((id, path, text, crlf))) = this.read_with(cx, |this, _| {
                (this.dirty && this.revision == revision).then(|| {
                    (
                        this.recovery_id.clone(),
                        this.path.clone(),
                        this.source.clone(),
                        this.line_ending == LineEnding::CrLf,
                    )
                })
            }) else {
                return;
            };
            let written = cx
                .background_executor()
                .spawn(async move {
                    session::write_recovery_text(&id, path.as_deref(), &text, crlf).is_ok()
                })
                .await;
            _ = this.update(cx, |this, _| {
                this.recovery_written |= written;
                this.recovery_task = None;
            });
        }));
    }

    /// Forget the unsaved changes written aside: they were saved or thrown
    /// away.
    pub fn discard_recovery(&mut self) {
        self.recovery_task = None;
        if self.recovery_written {
            session::remove_recovery(&self.recovery_id);
            self.recovery_written = false;
        }
    }

    // ---------------------------------------------------------------------
    // Settings

    fn apply_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let settings = AppSettings::get(cx).clone();
        let effective_layout = if settings.focus_mode {
            Layout::Editor
        } else {
            settings.layout
        };
        if effective_layout != self.last_layout {
            self.last_layout = effective_layout;
            self.column_drag = None;
            self.stop_auto_scroll(cx);
        }
        self.editor.update(cx, |editor, cx| {
            editor.set_soft_wrap(settings.soft_wrap, window, cx);
            editor.set_line_number(settings.line_numbers && !settings.focus_mode, window, cx);
            editor.set_folding(!settings.focus_mode, window, cx);
        });
        if self.hibernated {
            self.math_overflow_applied = settings.math_overflow;
            self.focus_block = None;
            self.sync_editor_highlighter(cx);
            self.sync_preview_content(cx);
            return;
        }
        self.sync_editor_highlighter(cx);
        self.sync_preview_content(cx);
        if Self::shows_editor(cx) {
            self.close_preview_find(false, window, cx);
        } else if self.preview_find.as_ref().is_some_and(|find| find.open) {
            self.apply_preview_find(false, cx);
        }
        if self.is_large_protected() {
            if self.live_editable.is_some() {
                self.live_close(window, cx);
            }
        } else if Self::is_live(cx) && self.live_editable.is_none() {
            let caret = self.editor.read(cx).cursor();
            self.live_open_at(caret, window, cx);
        } else if !Self::is_live(cx) && self.live_editable.is_some() {
            self.live_close(window, cx);
        }
        self.schedule_spell_check(false, cx);
        self.focus_block = None;
        self.update_focus_dimming(cx);
        self.update_syntax_highlighting(cx);
        if settings.math_overflow != self.math_overflow_applied {
            self.math_overflow_applied = settings.math_overflow;
            if Self::shows_preview(cx) {
                self.reparse_preview();
            } else {
                self.preview_stale = true;
            }
        }
    }

    // ---------------------------------------------------------------------
    // Spelling

    fn spell_language(cx: &App) -> Option<String> {
        let settings = AppSettings::get(cx);
        settings.spell_check.then(|| {
            settings
                .spell_language
                .clone()
                .unwrap_or_else(spell::default_language)
        })
    }

    /// Check spelling in the background, after a pause when `debounce`.
    fn schedule_spell_check(&mut self, debounce: bool, cx: &mut Context<Self>) {
        let Some(language) = Self::spell_language(cx) else {
            self.spell_task = None;
            if self.spell_checked.take().is_some() || !self.misspellings.is_empty() {
                self.misspellings = Arc::default();
                self.show_misspellings(cx);
            }
            return;
        };
        if self.spell_checked.as_ref() == Some(&(self.revision, language.clone())) {
            return;
        }
        let revision = self.revision;
        let source = self.source.clone();
        self.spell_task = Some(cx.spawn(async move |this, cx| {
            if debounce {
                cx.background_executor().timer(SPELL_DEBOUNCE).await;
            }
            let checked_language = language.clone();
            let found = cx
                .background_executor()
                .spawn(async move {
                    spell::dictionary(&language)
                        .map(|dictionary| spell::check(&source, &dictionary))
                        .unwrap_or_default()
                })
                .await;
            _ = this.update(cx, |this, cx| {
                if this.revision != revision
                    || Self::spell_language(cx).as_deref() != Some(checked_language.as_str())
                {
                    return;
                }
                this.spell_task = None;
                this.spell_checked = Some((revision, checked_language));
                this.misspellings = Arc::new(found);
                this.show_misspellings(cx);
            });
        }));
    }

    /// Check spelling again, now: the dictionary or the personal word list
    /// changed.
    pub fn recheck_spelling(&mut self, cx: &mut Context<Self>) {
        self.spell_checked = None;
        self.schedule_spell_check(false, cx);
    }

    fn show_misspellings(&mut self, cx: &mut Context<Self>) {
        let misspellings = self.misspellings.clone();
        self.editor.update(cx, |editor, cx| {
            let text = editor.text().clone();
            let Some(diagnostics) = editor.diagnostics_mut() else {
                return;
            };
            diagnostics.reset(&text);
            diagnostics.extend(misspellings.iter().map(|misspelling| {
                Diagnostic::new(
                    text.offset_to_position(misspelling.range.start)
                        ..text.offset_to_position(misspelling.range.end),
                    tr!("spell.unknown", word = misspelling.word),
                )
                .with_severity(DiagnosticSeverity::Info)
                .with_source(tr!("menu.spelling"))
            }));
            cx.notify();
        });
    }

    fn misspelling_at(&self, offset: usize) -> Option<&spell::Misspelling> {
        self.misspellings.iter().find(|misspelling| {
            misspelling.range.start <= offset && offset <= misspelling.range.end
        })
    }

    /// Replace a misspelled word with a suggestion, if the text there is
    /// still that word.
    pub fn replace_misspelling(
        &mut self,
        action: &ReplaceMisspelling,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = action.start..action.end;
        if self.source.get(range.clone()) != Some(action.word.as_ref()) {
            return;
        }
        self.editor.update(cx, |editor, cx| {
            editor.set_selected_range(range, cx);
            editor.replace(action.with.to_string(), window, cx);
        });
    }

    /// The editor's context menu: spelling suggestions for the word under
    /// the pointer, then the usual edit commands.
    fn context_menu(&self, menu: NativeMenu, cx: &App) -> NativeMenu {
        let mut menu = menu;
        // The editor is mid-update when it asks for its menu; a right-click
        // has already moved the caret to the word clicked.
        let cursor = self.last_cursor;
        if let Some(misspelling) = self.misspelling_at(cursor).cloned()
            && let Some(language) = Self::spell_language(cx)
            && let Some(dictionary) = spell::dictionary(&language)
        {
            let suggestions = spell::suggest(&dictionary, &misspelling.word);
            if suggestions.is_empty() {
                menu = menu.menu_with_disabled(
                    tr!("spell.no_suggestions"),
                    true,
                    Box::new(AddToDictionary(misspelling.word.clone().into())),
                );
            }
            for suggestion in suggestions {
                menu = menu.menu(
                    suggestion.clone(),
                    Box::new(ReplaceMisspelling {
                        start: misspelling.range.start,
                        end: misspelling.range.end,
                        word: misspelling.word.clone().into(),
                        with: suggestion.into(),
                    }),
                );
            }
            menu = menu
                .menu(
                    tr!("spell.add", word = misspelling.word),
                    Box::new(AddToDictionary(misspelling.word.into())),
                )
                .separator();
        }
        menu.menu(tr!("menu.cut"), Box::new(Cut))
            .menu(tr!("menu.copy"), Box::new(Copy))
            .menu(tr!("menu.paste"), Box::new(Paste))
            .separator()
            .menu(tr!("menu.copy_rich"), Box::new(CopyRichText))
            .separator()
            .menu(tr!("menu.select_all"), Box::new(SelectAll))
            .separator()
            .menu(tr!("menu.find"), Box::new(Search))
            .menu(tr!("menu.replace"), Box::new(Replace))
    }

    // ---------------------------------------------------------------------
    // Focus mode

    /// In focus mode, fade everything but the paragraph with the caret.
    fn update_focus_dimming(&mut self, cx: &mut Context<Self>) {
        let focus_mode = AppSettings::get(cx).focus_mode;
        if !focus_mode {
            if let Some(decorations) = self.focus_decorations.take() {
                decorations.clear(cx);
            }
            self.focus_block = None;
            return;
        }
        let cursor = self.cursor(cx);
        if self
            .focus_block
            .as_ref()
            .is_some_and(|block| block.start <= cursor && cursor <= block.end)
        {
            return;
        }
        let block = paragraph_at(&self.source, cursor);
        let len = self.source.len();
        let fade = HighlightStyle {
            fade_out: Some(FOCUS_FADE),
            ..HighlightStyle::default()
        };
        let decorations: Vec<TextDecoration> = [0..block.start, block.end..len]
            .into_iter()
            .filter(|range| !range.is_empty())
            .map(|range| TextDecoration::new(range, fade))
            .collect();
        self.focus_block = Some(block);
        match &self.focus_decorations {
            Some(collection) => collection.set(decorations, cx),
            None => {
                let collection = self.editor.update(cx, |editor, cx| {
                    editor.create_decorations_collection(decorations, cx)
                });
                self.focus_decorations = Some(collection);
            }
        }
    }

    /// Apply user-configured Markdown syntax colors to the plain editor.
    fn update_syntax_highlighting(&mut self, cx: &mut Context<Self>) {
        let colors = AppSettings::get(cx).syntax_colors.clone();
        if !self.highlighter_allowed(cx) || !colors.enabled {
            if let Some(decorations) = self.syntax_decorations.take() {
                decorations.clear(cx);
            }
            self.syntax_applied = None;
            return;
        }
        if !self.analysis_has_syntax && !self.source.is_empty() {
            if !(self.analysis_task.is_some() && self.analysis_task_wants_syntax) {
                self.schedule_analysis(false, cx);
            }
            return;
        }
        let key = (self.revision, colors.clone());
        if self.syntax_applied.as_ref() == Some(&key) {
            return;
        }
        let color = |hex: &str, fallback: u32| {
            gpui_kit::Hsla::from(gpui_kit::rgb(parse_hex_color(hex).unwrap_or(fallback)))
        };
        let defaults = SyntaxColors::default();
        let h_colors = [
            color(
                &colors.h1,
                parse_hex_color(&defaults.h1).unwrap_or(0xC2410C),
            ),
            color(
                &colors.h2,
                parse_hex_color(&defaults.h2).unwrap_or(0xB45309),
            ),
            color(
                &colors.h3,
                parse_hex_color(&defaults.h3).unwrap_or(0x15803D),
            ),
            color(
                &colors.h4,
                parse_hex_color(&defaults.h4).unwrap_or(0x0F766E),
            ),
            color(
                &colors.h5,
                parse_hex_color(&defaults.h5).unwrap_or(0x1D4ED8),
            ),
            color(
                &colors.h6,
                parse_hex_color(&defaults.h6).unwrap_or(0x6D28D9),
            ),
        ];
        let inline_math = color(
            &colors.inline_math,
            parse_hex_color(&defaults.inline_math).unwrap_or(0x7C3AED),
        );
        let block_math = color(
            &colors.block_math,
            parse_hex_color(&defaults.block_math).unwrap_or(0x0284C7),
        );
        let bold = color(
            &colors.bold,
            parse_hex_color(&defaults.bold).unwrap_or(0xBE123C),
        );
        let italic = color(
            &colors.italic,
            parse_hex_color(&defaults.italic).unwrap_or(0x0D9488),
        );
        let inline_code = color(
            &colors.inline_code,
            parse_hex_color(&defaults.inline_code).unwrap_or(0x059669),
        );
        let code_block = color(
            &colors.code_block,
            parse_hex_color(&defaults.code_block).unwrap_or(0x475569),
        );
        let len = self.source.len();
        let decorations: Vec<TextDecoration> = self
            .analysis
            .syntax_spans
            .iter()
            .filter(|span| span.range.end <= len && span.range.start < span.range.end)
            .map(|span| {
                let style = match span.kind {
                    crate::editor_highlight::SyntaxKind::Heading(level) => HighlightStyle {
                        color: Some(h_colors[usize::from(level.clamp(1, 6)) - 1]),
                        font_weight: Some(gpui_kit::FontWeight::BOLD),
                        ..HighlightStyle::default()
                    },
                    crate::editor_highlight::SyntaxKind::InlineMath => HighlightStyle {
                        color: Some(inline_math),
                        background_color: Some(inline_math.opacity(0.08)),
                        ..HighlightStyle::default()
                    },
                    crate::editor_highlight::SyntaxKind::BlockMath => HighlightStyle {
                        color: Some(block_math),
                        background_color: Some(block_math.opacity(0.10)),
                        ..HighlightStyle::default()
                    },
                    crate::editor_highlight::SyntaxKind::Bold => HighlightStyle {
                        color: Some(bold),
                        font_weight: Some(gpui_kit::FontWeight::BOLD),
                        ..HighlightStyle::default()
                    },
                    crate::editor_highlight::SyntaxKind::Italic => HighlightStyle {
                        color: Some(italic),
                        font_style: Some(gpui_kit::FontStyle::Italic),
                        ..HighlightStyle::default()
                    },
                    crate::editor_highlight::SyntaxKind::InlineCode => HighlightStyle {
                        color: Some(inline_code),
                        background_color: Some(inline_code.opacity(0.09)),
                        ..HighlightStyle::default()
                    },
                    crate::editor_highlight::SyntaxKind::CodeBlock => HighlightStyle {
                        color: Some(code_block),
                        ..HighlightStyle::default()
                    },
                };
                TextDecoration::new(span.range.clone(), style)
            })
            .collect();
        self.syntax_applied = Some(key);
        match &self.syntax_decorations {
            Some(collection) => collection.set(decorations, cx),
            None => {
                let collection = self.editor.update(cx, |editor, cx| {
                    editor.create_decorations_collection(decorations, cx)
                });
                self.syntax_decorations = Some(collection);
            }
        }
    }

    // ---------------------------------------------------------------------
    // Live Preview

    pub fn is_live(cx: &App) -> bool {
        let settings = AppSettings::get(cx);
        settings.layout == Layout::Live && !settings.focus_mode
    }

    /// Where keyboard focus belongs in the current layout.
    pub fn focus_target(&self, cx: &App) -> FocusHandle {
        // By the layout, not whether a block is open: a layout just chosen
        // opens or closes the block editor after focus is given.
        if self.is_large_protected() {
            self.editor.focus_handle(cx)
        } else if Self::is_live(cx) {
            if self.live_editor_mounted_readonly(cx) {
                self.live_editor.focus_handle(cx)
            } else {
                self.preview.read(cx).focus_handle().clone()
            }
        } else if Self::shows_editor(cx) {
            self.editor.focus_handle(cx)
        } else {
            self.preview.read(cx).focus_handle().clone()
        }
    }

    fn live_editor_mounted_readonly(&self, cx: &App) -> bool {
        if self.source.trim().is_empty() {
            return true;
        }
        if self.live_editable.is_none() {
            return false;
        }
        let Some(focus) = self.live_state.focus() else {
            return false;
        };
        let Some(index) = self
            .live_index
            .as_ref()
            .filter(|index| index.matches(&self.source))
        else {
            return false;
        };
        let Some(block_ix) = find::block_index_for_offset(&index.blocks, focus.start) else {
            return false;
        };
        self.preview
            .read(cx)
            .list_state()
            .bounds_for_item(block_ix)
            .is_some()
    }

    /// Return cached `(blocks, editables)` for `source`, reparsing at most
    /// once per distinct document snapshot.
    fn live_index_for(
        &mut self,
        source: &SharedString,
    ) -> (Arc<[Range<usize>]>, Arc<[live::Editable]>) {
        if let Some(cached) = &self.live_index
            && cached.matches(source)
        {
            return (cached.blocks.clone(), cached.editables.clone());
        }
        let (blocks, lists, editables) = live::blocks_lists_and_editables(source);
        let blocks: Arc<[Range<usize>]> = Arc::from(blocks);
        let lists: Arc<[Range<usize>]> = Arc::from(lists);
        let editables: Arc<[live::Editable]> = Arc::from(editables);
        self.live_index = Some(LiveIndex {
            source: source.clone(),
            blocks: blocks.clone(),
            lists,
            editables: editables.clone(),
        });
        (blocks, editables)
    }

    fn live_lists_for(&mut self, source: &SharedString) -> Arc<[Range<usize>]> {
        if let Some(cached) = &self.live_index
            && cached.matches(source)
        {
            return cached.lists.clone();
        }
        let _ = self.live_index_for(source);
        self.live_index
            .as_ref()
            .expect("populated above")
            .lists
            .clone()
    }

    fn set_live_list_selection(
        &mut self,
        selection: Option<LiveListSelection>,
        cx: &mut Context<Self>,
    ) {
        // Keep an empty `anchor == head` selection while actively dragging so
        // dragging back across the anchor and onward in the opposite direction
        // never stalls; only the visible highlight and edit range are filtered.
        let stored = selection.filter(|sel| self.live_list_dragging || !sel.is_empty());
        if self.live_list_selection == stored {
            return;
        }
        let range = stored
            .as_ref()
            .filter(|sel| !sel.is_empty())
            .map(LiveListSelection::range);
        self.live_list_selection = stored;
        self.live_state.set_list_selection(range.clone());
        self.live_editor
            .update(cx, |editor, cx| editor.set_list_selection(range, cx));
        self.preview.update(cx, |_, cx| cx.notify());
        cx.notify();
    }

    fn live_list_range(&self) -> Option<Range<usize>> {
        self.live_list_selection
            .as_ref()
            .filter(|sel| !sel.is_empty())
            .map(LiveListSelection::range)
    }

    fn live_list_block_at_point(
        &mut self,
        point: Point<Pixels>,
        source: &SharedString,
        cx: &App,
    ) -> Option<Range<usize>> {
        let (blocks, _) = self.live_index_for(source);
        let lists = self.live_lists_for(source);
        if lists.is_empty() {
            return None;
        }
        let list = self.preview.read(cx).list_state();
        if list.item_count() != blocks.len() {
            return None;
        }
        let ix = (0..blocks.len()).find(|&ix| {
            list.bounds_for_item(ix).is_some_and(|row| {
                row.top() <= point.y
                    && point.y < row.bottom()
                    && row.left() <= point.x
                    && point.x < row.right()
            })
        })?;
        let block = &blocks[ix];
        lists
            .iter()
            .find(|range| range.start == block.start && range.end == block.end)
            .cloned()
    }

    fn live_list_hit_offset(
        &self,
        point: Point<Pixels>,
        block: &Range<usize>,
        editables: &[live::Editable],
        anchor_hint: Option<usize>,
        source: &str,
        cx: &App,
    ) -> Option<usize> {
        let editor = self.live_editor.read(cx);
        let hit = editor.locate_hit(point)?;
        let raw = match hit {
            Hit::Offset(offset) => offset,
            Hit::Object { start, end } => match editor.object_bounds(start) {
                Some(bounds) => {
                    // Avoid turning a tiny jitter inside a single object block
                    // into a full-block selection; expand atomically once the
                    // selection enters from outside or crosses its edge.
                    if let Some(anchor) = anchor_hint {
                        if start <= anchor && anchor <= end && bounds.contains(&point) {
                            anchor
                        } else if anchor > start && point.y < bounds.bottom() {
                            start
                        } else if anchor < end && point.y >= bounds.top() {
                            end
                        } else if point.y < bounds.center().y {
                            start
                        } else {
                            end
                        }
                    } else if point.y < bounds.center().y {
                        start
                    } else {
                        end
                    }
                }
                None => start,
            },
        };
        let clamped = floor_char_boundary(source, raw.clamp(block.start, block.end));
        Some(match anchor_hint {
            Some(anchor) => {
                live::clamp_list_selection_head(source, block, editables, anchor, clamped)
            }
            None => clamped,
        })
    }

    fn live_source_snapshot(&self, cx: &App) -> SharedString {
        if !self.source.is_empty() {
            self.source.clone()
        } else {
            self.editor.read(cx).value()
        }
    }

    fn finish_list_drag(&mut self, cx: &mut Context<Self>) {
        self.live_press_list_block = None;
        self.live_list_dragging = false;
        self.live_press = None;
        self.live_editor
            .update(cx, |editor, _| editor.end_selecting());
        if self
            .live_list_selection
            .as_ref()
            .is_some_and(LiveListSelection::is_empty)
        {
            self.set_live_list_selection(None, cx);
        }
    }

    fn cancel_pending_list_drag(&mut self, cx: &mut Context<Self>) {
        if self.pending_list_drag.take().is_some() {
            self.live_editor.update(cx, |editor, cx| editor.reveal(cx));
        }
    }

    fn live_copy_list_selection(&self, cx: &mut Context<Self>) -> bool {
        let Some(range) = self.live_list_range() else {
            return false;
        };
        let source = self.editor.read(cx).value();
        if let Some(text) = source.get(range) {
            cx.write_to_clipboard(ClipboardItem::new_string(text.to_string()));
        }
        true
    }

    fn live_cut_list_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(range) = self.live_list_range() else {
            return false;
        };
        let source = self.editor.read(cx).value();
        if let Some(text) = source.get(range.clone()) {
            cx.write_to_clipboard(ClipboardItem::new_string(text.to_string()));
        }
        let caret = range.start;
        self.set_live_list_selection(None, cx);
        self.apply(
            Edit {
                range,
                text: String::new(),
                selection: caret..caret,
            },
            window,
            cx,
        );
        true
    }

    fn live_paste_list_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(range) = self.live_list_range() else {
            return false;
        };
        let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) else {
            return true;
        };
        let text = text.replace("\r\n", "\n");
        let caret = range.start + text.len();
        self.set_live_list_selection(None, cx);
        self.apply(
            Edit {
                range,
                text,
                selection: caret..caret,
            },
            window,
            cx,
        );
        true
    }

    fn live_delete_list_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(range) = self.live_list_range() else {
            return false;
        };
        let caret = range.start;
        self.set_live_list_selection(None, cx);
        self.apply(
            Edit {
                range,
                text: String::new(),
                selection: caret..caret,
            },
            window,
            cx,
        );
        true
    }

    fn live_replace_list_selection(
        &mut self,
        text: String,
        mark: bool,
        mark_selected: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(range) = self.live_list_range() else {
            return;
        };
        let start = range.start;
        let caret = start + text.len();
        self.set_live_list_selection(None, cx);
        self.live_ime_undo_open = false;
        self.apply(
            Edit {
                range,
                text: text.clone(),
                selection: caret..caret,
            },
            window,
            cx,
        );
        if mark && !text.is_empty() {
            let source = self.editor.read(cx).value();
            if let Some(editable) = self.live_editable.as_ref()
                && start >= editable.range.start
                && caret <= editable.range.end
                && source.get(start..caret) == Some(text.as_str())
            {
                let local_start = start - editable.range.start;
                let local_mark = local_start..local_start + text.len();
                let local_sel = mark_selected
                    .map(|r| local_start + r.start..local_start + r.end)
                    .unwrap_or(local_mark.end..local_mark.end);
                self.live_ime_undo_open = true;
                self.live_editor.update(cx, |editor, cx| {
                    editor.set_marked_range(local_mark, local_sel, cx)
                });
            }
        }
    }

    fn live_collapse_list_selection(
        &mut self,
        to_end: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(range) = self.live_list_range() else {
            return false;
        };
        let caret = if to_end { range.end } else { range.start };
        self.set_live_list_selection(None, cx);
        self.live_open_at(caret, window, cx);
        self.live_reveal(window, cx);
        true
    }

    fn live_select_list_boundary(
        &mut self,
        to_end: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(mut sel) = self.live_list_selection.clone() else {
            return false;
        };
        if sel.is_empty() {
            return false;
        }
        let source = self.live_source_snapshot(cx);
        let (_, editables) = self.live_index_for(&source);
        let target = if to_end {
            sel.block.end
        } else {
            sel.block.start
        };
        sel.head =
            live::clamp_list_selection_head(&source, &sel.block, &editables, sel.anchor, target);
        sel.goal_x = None;
        if sel.is_empty() {
            let caret = sel.head;
            self.set_live_list_selection(None, cx);
            self.live_open_at(caret, window, cx);
        } else {
            self.set_live_list_selection(Some(sel), cx);
        }
        true
    }

    fn live_select_list_word(
        &mut self,
        forward: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(mut sel) = self.live_list_selection.clone() else {
            return false;
        };
        if sel.is_empty() {
            return false;
        }
        let source = self.live_source_snapshot(cx);
        let (blocks, editables) = self.live_index_for(&source);
        let head_editable = live::editable_at_in(&source, &blocks, &editables, sel.head);
        let next = if forward {
            let local = sel.head.saturating_sub(head_editable.range.start);
            let slice = source.get(head_editable.range.clone()).unwrap_or_default();
            let word = head_editable.range.start + live_inline::next_word(slice, local);
            if word == sel.head {
                live::step_in_list(&source, &sel.block, &editables, sel.head, true)
            } else {
                word
            }
        } else {
            let local = sel.head.saturating_sub(head_editable.range.start);
            let slice = source.get(head_editable.range.clone()).unwrap_or_default();
            let word = head_editable.range.start + live_inline::previous_word(slice, local);
            if word == sel.head {
                live::step_in_list(&source, &sel.block, &editables, sel.head, false)
            } else {
                word
            }
        };
        sel.head =
            live::clamp_list_selection_head(&source, &sel.block, &editables, sel.anchor, next);
        sel.goal_x = None;
        if sel.is_empty() {
            let caret = sel.head;
            self.set_live_list_selection(None, cx);
            self.live_open_at(caret, window, cx);
        } else {
            self.set_live_list_selection(Some(sel), cx);
        }
        true
    }

    fn live_select_extend(
        &mut self,
        direction: live::Direction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.live_editor.focus_handle(cx).is_focused(window) {
            return false;
        }
        let source = self.editor.read(cx).value();
        let (blocks, editables) = self.live_index_for(&source);
        let lists = self.live_lists_for(&source);

        if let Some(mut sel) = self.live_list_selection.clone() {
            let new_head = match direction {
                live::Direction::Left => {
                    sel.goal_x = None;
                    live::step_in_list(&source, &sel.block, &editables, sel.head, false)
                }
                live::Direction::Right => {
                    sel.goal_x = None;
                    live::step_in_list(&source, &sel.block, &editables, sel.head, true)
                }
                live::Direction::Up | live::Direction::Down => {
                    let up = matches!(direction, live::Direction::Up);
                    let x = sel
                        .goal_x
                        .or_else(|| self.live_editor.read(cx).offset_x(sel.head));
                    sel.goal_x = x;
                    let head_editable =
                        live::editable_at_in(&source, &blocks, &editables, sel.head);
                    match live::neighbor_in_list(&editables, &sel.block, &head_editable, direction)
                    {
                        Some(target) => {
                            let placed = x.and_then(|x| {
                                self.live_editor.read(cx).offset_at_x_in_range(
                                    target.range.start,
                                    target.range.end,
                                    x,
                                    up,
                                )
                            });
                            placed.unwrap_or(if up {
                                target.range.end
                            } else {
                                target.range.start
                            })
                        }
                        None => sel.head,
                    }
                }
            };
            sel.head = live::clamp_list_selection_head(
                &source, &sel.block, &editables, sel.anchor, new_head,
            );
            if sel.is_empty() {
                let caret = sel.head;
                self.set_live_list_selection(None, cx);
                self.live_open_at(caret, window, cx);
            } else {
                self.set_live_list_selection(Some(sel), cx);
            }
            return true;
        }

        let Some(editable) = self.live_editable.clone() else {
            return false;
        };
        if matches!(editable.target, live::Target::Cell { .. }) {
            return false;
        }
        let Some(block) = live::list_block_for(&lists, editable.range.start) else {
            return false;
        };
        let (local_sel, local_anchor, cursor, len, at_edge, x) = {
            let editor = self.live_editor.read(cx);
            let sel = editor.selected_range();
            let cursor = editor.cursor();
            let len = editor.value().len();
            let at_edge = match direction {
                live::Direction::Left => cursor == 0,
                live::Direction::Right => cursor == len,
                live::Direction::Up => editor.on_edge_row(true),
                live::Direction::Down => editor.on_edge_row(false),
            };
            (
                sel,
                editor.anchor_offset(),
                cursor,
                len,
                at_edge,
                editor.caret_x(),
            )
        };
        let _ = (local_sel, cursor, len);
        if !at_edge {
            return false;
        }
        let Some(target) = live::neighbor_in_list(&editables, &block, &editable, direction) else {
            return false;
        };
        let up = matches!(direction, live::Direction::Up | live::Direction::Left);
        let head = match direction {
            live::Direction::Left => target.range.end,
            live::Direction::Right => target.range.start,
            live::Direction::Up | live::Direction::Down => x
                .and_then(|x| {
                    self.live_editor.read(cx).offset_at_x_in_range(
                        target.range.start,
                        target.range.end,
                        x,
                        up,
                    )
                })
                .unwrap_or(if up {
                    target.range.end
                } else {
                    target.range.start
                }),
        };
        let sel = LiveListSelection {
            block,
            anchor: local_anchor,
            head: floor_char_boundary(&source, head),
            goal_x: matches!(direction, live::Direction::Up | live::Direction::Down)
                .then_some(x)
                .flatten(),
        };
        if !sel.is_empty() {
            self.set_live_list_selection(Some(sel), cx);
        }
        true
    }

    fn resolve_pending_list_drag(
        &mut self,
        frames: u8,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let document = cx.entity().downgrade();
        window.on_next_frame(move |window, cx| {
            _ = document.update(cx, |this, cx| {
                let Some(pending) = this.pending_list_drag.clone() else {
                    return;
                };
                if this.live_state.focus().as_ref() != Some(&pending.block)
                    || this.live_editor.read(cx).generation() != pending.generation
                {
                    this.cancel_pending_list_drag(cx);
                    return;
                }
                let source = this.live_source_snapshot(cx);
                let (_, editables) = this.live_index_for(&source);
                let anchor = this.live_list_hit_offset(
                    pending.press,
                    &pending.block,
                    &editables,
                    None,
                    &source,
                    cx,
                );
                let head = anchor.and_then(|a| {
                    this.live_list_hit_offset(
                        pending.current,
                        &pending.block,
                        &editables,
                        Some(a),
                        &source,
                        cx,
                    )
                });
                if let (Some(anchor), Some(head)) = (anchor, head) {
                    this.pending_list_drag = None;
                    this.live_editor.update(cx, |editor, cx| editor.reveal(cx));
                    if pending.released {
                        if anchor != head {
                            this.live_editor
                                .update(cx, |editor, cx| editor.focus(window, cx));
                            this.set_live_list_selection(
                                Some(LiveListSelection {
                                    block: pending.block,
                                    anchor,
                                    head,
                                    goal_x: None,
                                }),
                                cx,
                            );
                        } else {
                            this.live_open_at(anchor, window, cx);
                        }
                    } else {
                        this.live_list_dragging = true;
                        this.live_editor
                            .update(cx, |editor, cx| editor.focus(window, cx));
                        this.set_live_list_selection(
                            Some(LiveListSelection {
                                block: pending.block,
                                anchor,
                                head,
                                goal_x: None,
                            }),
                            cx,
                        );
                    }
                    return;
                }
                if frames > 0 {
                    this.resolve_pending_list_drag(frames - 1, window, cx);
                } else {
                    this.cancel_pending_list_drag(cx);
                }
            });
        });
    }

    fn auto_scroll_list_drag(&self, pointer_y: Pixels, cx: &App) {
        let list = self.preview.read(cx).list_state();
        let viewport = list.viewport_bounds();
        let edge = px(12.);
        let delta = if pointer_y < viewport.top() + edge {
            -((viewport.top() + edge - pointer_y).min(px(16.)))
        } else if pointer_y > viewport.bottom() - edge {
            (pointer_y - (viewport.bottom() - edge)).min(px(16.))
        } else {
            return;
        };
        list.scroll_by(delta);
    }

    /// Return top-level block ranges for `source`, reusing `live_index` when
    /// it matches (and populating it if `source` matches `self.source`).
    fn live_blocks_for_str(&mut self, source: &str) -> Arc<[Range<usize>]> {
        if let Some(cached) = &self.live_index
            && cached.matches_str(source)
        {
            return cached.blocks.clone();
        }
        if self.source.len() == source.len()
            && (self.source.as_ptr() == source.as_ptr() || self.source.as_ref() == source)
        {
            let source = self.source.clone();
            return self.live_index_for(&source).0;
        }
        Arc::from(live::blocks(source))
    }

    /// Edit the part of the document holding `offset` (a caret position).
    fn live_open_at(&mut self, offset: usize, window: &mut Window, cx: &mut Context<Self>) {
        let source = self.editor.read(cx).value();
        let (blocks, editables) = self.live_index_for(&source);
        let editable = live::editable_at_in(&source, &blocks, &editables, offset);
        self.live_open(&source, editable, offset..offset, window, cx);
    }

    /// Edit `editable` in place, with `selection` (in the source) selected.
    fn live_open(
        &mut self,
        source: &SharedString,
        editable: live::Editable,
        selection: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = editable.range.start.min(source.len())..editable.range.end.min(source.len());
        let local = |offset: usize| offset.clamp(range.start, range.end) - range.start;
        let local_selection = local(selection.start)..local(selection.end);
        let text = source[range.clone()].to_string();
        let mode = editable.mode();
        let frame = live::frame_for(source, &editable);
        let prefix = editable.line_prefix.clone();
        self.live_typing = None;
        self.live_ime_undo_open = false;
        self.live_list_selection = None;
        self.live_list_dragging = false;
        self.live_state.set_list_selection(None);
        self.live_filling = true;
        let generation = self.live_state.bump_generation();
        self.live_editor.update(cx, |editor, cx| {
            editor.set_value(text, range.start, mode, frame, prefix, generation, cx);
            editor.set_selected_range(local_selection.clone(), cx);
            editor.focus(window, cx);
        });
        self.live_filling = false;
        let caret = range.start + local_selection.end;
        self.editor.update(cx, |editor, cx| {
            // The editor in place has none, so the two stay alike.
            editor.set_auto_close(false, window, cx);
            editor.set_selected_range(caret..caret, cx);
        });
        // The block it's in, whose other paragraphs the editor draws too.
        let focus = match &editable.target {
            live::Target::Blank { block, .. } | live::Target::Empty { block } => {
                Some(block.clone())
            }
            _ => self
                .live_index_for(source)
                .0
                .iter()
                .find(|block| {
                    block.start <= editable.range.start && editable.range.start <= block.end
                })
                .cloned(),
        };
        self.live_state.set_focus(focus);
        self.live_state.set(Some(editable.clone()));
        self.live_editable = Some(editable);
        self.reparse_preview();
        cx.notify();
    }

    /// A parse that changes how many top-level blocks there are rebuilds the
    /// preview's rows, scrolled back to the top. In Live Preview, where the
    /// preview is what's scrolled, tell the rows which blocks changed first,
    /// so the rest keep their place and the scroll position.
    fn keep_live_rows(&mut self, preview: &Entity<TextViewState>, cx: &mut Context<Self>) {
        if !Self::is_live(cx) {
            self.live_rows = None;
            return;
        }
        let preview = preview.read(cx);
        let rendered = preview.rendered_text();
        let source = rendered.source();
        if self
            .live_rows
            .as_ref()
            .is_some_and(|(text, _)| text.as_ref() == source)
        {
            return;
        }
        let blocks = self.live_blocks_for_str(source);
        let saved_source = if self.source.len() == source.len()
            && (self.source.as_ptr() == source.as_ptr() || self.source.as_ref() == source)
        {
            self.source.clone()
        } else {
            SharedString::from(source.to_string())
        };
        let Some((old_source, old)) = self.live_rows.replace((saved_source, blocks.clone())) else {
            return;
        };
        let new = &blocks;
        let list = preview.list_state();
        if old.len() == new.len() || list.item_count() != old.len() {
            return;
        }
        let (replaced, count) = live::changed_blocks(&old_source, &old, source, new);
        // Measured again in place, the rows keep an offset inside them.
        if !replaced.is_empty() {
            list.remeasure_items(replaced.clone());
        }
        if count > replaced.len() {
            list.splice(replaced.end..replaced.end, count - replaced.len());
        } else {
            list.splice(replaced.start + count..replaced.end, 0);
        }
    }

    fn live_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.live_editor.update(cx, |editor, cx| {
            editor.set_list_selection(None, cx);
            editor.stop_blink(cx);
        });
        if let Some(editable) = self.live_editable.take() {
            let caret = editable.range.start + self.live_editor.read(cx).cursor();
            self.editor.update(cx, |editor, cx| {
                editor.set_selected_range(caret..caret, cx);
                editor.set_auto_close(true, window, cx);
            });
        }
        self.live_undo.clear();
        self.live_redo.clear();
        self.live_index = None;
        self.live_typing = None;
        self.live_ime_undo_open = false;
        self.live_press_list_block = None;
        self.live_list_selection = None;
        self.live_list_dragging = false;
        self.pending_list_drag = None;
        self.live_state.set_list_selection(None);
        self.live_state.set(None);
        self.live_state.set_focus(None);
        self.reparse_preview();
        cx.notify();
    }

    /// Have the preview parse again, as what's being edited moved.
    fn reparse_preview(&mut self) {
        self.parser_revision += 1;
        self.markdown_extensions = self
            .markdown_extensions
            .clone()
            .parser_revision(self.parser_revision);
    }

    /// Keep a reversible delta step to undo what just happened.
    fn live_push_undo(&mut self, step: LiveUndoStep) {
        self.live_redo.clear();
        if step.is_noop() {
            return;
        }
        self.live_undo.push(step);
        if self.live_undo.len() > LIVE_UNDO_LIMIT {
            self.live_undo.remove(0);
        }
    }

    /// Record a single-character edit, coalescing it into the previous step
    /// when it cleanly adjoins. Returns whether the typing burst remains open.
    fn live_record_typing(&mut self, step: LiveUndoStep, continues: bool) -> bool {
        self.live_redo.clear();
        if step.is_noop() {
            return true;
        }
        if continues
            && let Some(prev) = self.live_undo.last_mut()
            && prev.try_coalesce(&step)
        {
            if prev.is_noop() {
                self.live_undo.pop();
                return false;
            }
            return true;
        }
        self.live_undo.push(step);
        if self.live_undo.len() > LIVE_UNDO_LIMIT {
            self.live_undo.remove(0);
        }
        true
    }

    /// The editor in place changed: make the same change to the document.
    fn live_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.live_filling {
            return;
        }
        let Some(editable) = self.live_editable.clone() else {
            return;
        };
        let region = editable.range.clone();
        let source = self.editor.read(cx).value();
        let Some(old) = source.get(region.clone()) else {
            return;
        };
        let (range, inserted, removed, new_len, typing, cursor) = {
            let live = self.live_editor.read(cx);
            let new = live.value();
            let (range, inserted) = live::diff(old, new);
            if range.is_empty() && inserted.is_empty() {
                return;
            }
            let removed = &old[range.clone()];
            let typing = inserted.chars().count() <= 1 && removed.chars().count() <= 1;
            (
                range,
                inserted.to_string(),
                removed.to_string(),
                new.len(),
                typing,
                live.cursor(),
            )
        };
        let changed = region.start + range.start..region.start + range.end;
        let caret = region.start + cursor;
        let delta = inserted.len() as isize - removed.len() as isize;
        let ime_was_open = self.live_ime_undo_open;
        let step = LiveUndoStep {
            range: changed.clone(),
            removed,
            inserted: inserted.clone(),
            caret_before: changed.start,
            caret_after: caret,
        };
        let keep_burst = if ime_was_open
            && self
                .live_undo
                .last_mut()
                .is_some_and(|prev| prev.try_coalesce_ime(&step))
        {
            self.live_redo.clear();
            false
        } else if typing {
            // Typing a character at a time is one step to undo, until a pause,
            // a move elsewhere, or a non-adjacent edit.
            let continues = self.live_typing.is_some_and(|(at, place)| {
                at.elapsed() < LIVE_TYPING_PAUSE && place == region.start
            });
            self.live_record_typing(step, continues)
        } else {
            self.live_push_undo(step);
            false
        };
        self.live_ime_undo_open = ime_was_open && self.live_editor.read(cx).is_marked();
        self.live_typing = keep_burst.then(|| (Instant::now(), region.start));

        let utf16 = live::utf16_range(&source, &changed);
        self.live_filling = true;
        self.editor.update(cx, |editor, cx| {
            // As typed, so the editor's undo groups it as typing.
            editor.replace_text_in_range(Some(utf16), &inserted, window, cx);
            editor.set_selected_range(caret..caret, cx);
        });
        self.live_filling = false;

        // What's edited now: the same part, grown or shrunk, or something
        // the edit made of it (a blank line splits a paragraph, `- ` starts
        // a list item), which is then edited instead.
        let source = self.editor.read(cx).value();
        let grown = live::Editable {
            range: region.start..region.start + new_len,
            ..editable
        };
        let (blocks, editables) = self.live_index_for(&source);
        let now = live::editable_at_in(&source, &blocks, &editables, caret);
        if now.same_place(&grown) && now.range == grown.range {
            // Keep `live_state.focus()` and companion offsets in sync with
            // the edited block's new byte length before the next reparse.
            let focus = blocks
                .iter()
                .find(|block| block.start <= now.range.start && now.range.start <= block.end)
                .cloned();
            self.live_state.set_focus(focus);
            self.live_state.set(Some(now.clone()));
            self.live_editable = Some(now);
            if delta != 0 {
                self.live_editor
                    .update(cx, |editor, _| editor.shift_companions(region.end, delta));
            }
        } else {
            let selection = self.live_editor.read(cx).selected_range();
            let selection = region.start + selection.start..region.start + selection.end;
            self.live_open(&source, now, selection, window, cx);
        }
        self.live_reveal(window, cx);
    }

    /// Arrow keys at the edge of what's edited move to the part next to it.
    /// Returns whether the key was handled.
    fn live_move(
        &mut self,
        direction: live::Direction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(editable) = self.live_editable.clone() else {
            return false;
        };
        if !self.live_editor.focus_handle(cx).is_focused(window) {
            return false;
        }
        if let Some(range) = self.live_list_range() {
            let caret = match direction {
                live::Direction::Left | live::Direction::Up => range.start,
                live::Direction::Right | live::Direction::Down => range.end,
            };
            self.set_live_list_selection(None, cx);
            self.live_open_at(caret, window, cx);
            self.live_reveal(window, cx);
            return true;
        }
        let editor = self.live_editor.read(cx);
        let selection = editor.selected_range();
        let len = editor.value().len();
        let at_edge = selection.is_empty()
            && match direction {
                live::Direction::Left => selection.start == 0,
                live::Direction::Right => selection.end == len,
                live::Direction::Up => editor.on_edge_row(true),
                live::Direction::Down => editor.on_edge_row(false),
            };
        if !at_edge {
            return false;
        }
        let x = editor.caret_x();
        let source = self.editor.read(cx).value();
        let (_, editables) = self.live_index_for(&source);
        let Some(target) = live::neighbor_in(&editables, &editable, direction) else {
            return false;
        };
        let up = matches!(direction, live::Direction::Up | live::Direction::Left);
        let caret = if up {
            target.range.end
        } else {
            target.range.start
        };
        self.live_open(&source, target, caret..caret, window, cx);
        if let (live::Direction::Up | live::Direction::Down, Some(x)) = (direction, x) {
            self.live_editor.update(cx, |editor, cx| {
                editor.place(Placement { x, last_row: up }, cx)
            });
        }
        self.live_reveal(window, cx);
        true
    }

    /// Ctrl-Home and Ctrl-End go to the document's start and end.
    fn live_document_edge(
        &mut self,
        end: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.live_editable.is_none() {
            return false;
        }
        let at = if end {
            self.editor.read(cx).text().len()
        } else {
            0
        };
        self.live_open_at(at, window, cx);
        self.live_reveal(window, cx);
        true
    }

    /// Backspace at the start of what's edited, or Delete at its end:
    /// remove a list item's marker, or join it to the paragraph or heading
    /// next to it, as word processors do. Returns whether the key was
    /// handled.
    fn live_join(&mut self, backward: bool, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(editable) = self.live_editable.clone() else {
            return false;
        };
        if !self.live_editor.focus_handle(cx).is_focused(window) {
            return false;
        }
        let selection = self.live_editor.read(cx).selected_range();
        let len = self.live_editor.read(cx).value().len();
        let at_edge = if backward {
            selection == (0..0)
        } else {
            selection == (len..len)
        };
        if !at_edge {
            return false;
        }
        if matches!(editable.target, live::Target::Cell { .. }) {
            // Cells keep to themselves, unless cells are selected, which the
            // editor clears.
            return !self.live_editor.read(cx).has_cell_selection();
        }
        let source = self.editor.read(cx).value();
        let line_start = source[..editable.range.start]
            .rfind('\n')
            .map_or(0, |ix| ix + 1);
        let marker = &source[line_start..editable.range.start];
        if backward
            && matches!(
                editable.target,
                live::Target::Paragraph | live::Target::Empty { .. }
            )
            && !marker.trim().is_empty()
            && !marker.trim_start().starts_with('>')
        {
            // A list item's text: its marker goes first.
            let at = line_start;
            self.apply(
                Edit {
                    range: line_start..editable.range.start,
                    text: String::new(),
                    selection: at..at,
                },
                window,
                cx,
            );
            return true;
        }
        let direction = if backward {
            live::Direction::Left
        } else {
            live::Direction::Right
        };
        let (_, editables) = self.live_index_for(&source);
        let Some(other) = live::neighbor_in(&editables, &editable, direction) else {
            return true;
        };
        let joinable = |target: &live::Target| {
            matches!(
                target,
                live::Target::Paragraph
                    | live::Target::Heading(_)
                    | live::Target::Empty { .. }
                    | live::Target::Blank { .. }
            )
        };
        if !joinable(&editable.target) || !joinable(&other.target) {
            // Next to code or a table: just go there.
            let caret = if backward {
                other.range.end
            } else {
                other.range.start
            };
            self.live_open(&source, other, caret..caret, window, cx);
            return true;
        }
        let (range, caret) = if backward {
            (other.range.end..editable.range.start, other.range.end)
        } else {
            (editable.range.end..other.range.start, editable.range.end)
        };
        self.apply(
            Edit {
                range,
                text: String::new(),
                selection: caret..caret,
            },
            window,
            cx,
        );
        true
    }

    /// Where the line with the marker of the list item being edited starts,
    /// if a list item's text is being edited.
    fn live_item_line(&self, cx: &App) -> Option<usize> {
        let editable = self.live_editable.as_ref()?;
        if !matches!(
            editable.target,
            live::Target::Paragraph | live::Target::Empty { .. }
        ) {
            return None;
        }
        let source = self.editor.read(cx).value();
        let start = source[..editable.range.start]
            .rfind('\n')
            .map_or(0, |ix| ix + 1);
        let marker = source[start..editable.range.start].trim_start_matches(['>', ' ', '\t']);
        smart_edit::next_list_marker(marker).map(|_| start)
    }

    /// Enter in Live Preview. In a list item's text it starts a new item,
    /// taking the text after the caret, from any of the item's lines; on
    /// an empty item or quote line it ends the list or quote; in a
    /// paragraph or heading the editor starts a new paragraph (returning
    /// `false`); elsewhere (tables, code) it works as in the editor.
    fn live_enter(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if !self.live_editor.focus_handle(cx).is_focused(window) {
            return false;
        }
        if self.live_editable.is_none() {
            return false;
        }
        if let Some(range) = self.live_list_range() {
            let source = self.live_source_snapshot(cx);
            let line = source[..range.start].rfind('\n').map_or(0, |ix| ix + 1);
            let prefix = &source[line..range.start];
            let lead_len = prefix.len() - prefix.trim_start_matches(['>', ' ', '\t']).len();
            let lead = &prefix[..lead_len];
            let insert = smart_edit::next_list_marker(&prefix[lead_len..])
                .map(|marker| format!("\n{lead}{marker}"))
                .unwrap_or_else(|| "\n".to_string());
            let caret = range.start + insert.len();
            self.set_live_list_selection(None, cx);
            self.apply(
                Edit {
                    range,
                    text: insert,
                    selection: caret..caret,
                },
                window,
                cx,
            );
            return true;
        }
        let Some(editable) = self.live_editable.clone() else {
            return false;
        };
        let (text, selection) = self.editing(cx);
        let line = text[..editable.range.start]
            .rfind('\n')
            .map_or(0, |ix| ix + 1);
        let prefix = &text[line..editable.range.start];
        let lead_len = prefix.len() - prefix.trim_start_matches(['>', ' ', '\t']).len();
        let lead = &prefix[..lead_len];
        let own = text[editable.range.clone()].trim();
        let empty = own.is_empty() || matches!(own, "[ ]" | "[x]" | "[X]");
        match &editable.target {
            live::Target::Empty { .. } | live::Target::Paragraph if empty => {
                // Nothing in it: Enter ends the list or quote. A nested
                // item steps out a level, as in the editor.
                if lead.contains([' ', '\t']) && !lead.contains('>') {
                    return self.smart_key(smart_edit::enter, window, cx);
                }
                let end = text[line..].find('\n').map_or(text.len(), |ix| line + ix);
                // The line becomes a blank one after a blank line, for a
                // paragraph rather than more of what's before. An empty
                // quote line before it goes too.
                let mut start = line;
                if let Some(previous) = line.checked_sub(1) {
                    let previous_start = text[..previous].rfind('\n').map_or(0, |ix| ix + 1);
                    let previous_line = &text[previous_start..previous];
                    if previous_line.contains('>')
                        && previous_line.trim_matches(['>', ' ', '\t']).is_empty()
                    {
                        start = previous_start;
                    }
                }
                let (range, insert) = match start.checked_sub(1) {
                    Some(newline) => (newline..end, "\n\n"),
                    None => (0..end, ""),
                };
                let caret = range.start + insert.len();
                self.apply(
                    Edit {
                        range,
                        text: insert.to_string(),
                        selection: caret..caret,
                    },
                    window,
                    cx,
                );
                true
            }
            live::Target::Paragraph => {
                let Some(marker) = smart_edit::next_list_marker(&prefix[lead_len..]) else {
                    // A paragraph (in a quote too): the editor starts the
                    // next one.
                    return false;
                };
                let insert = format!("\n{lead}{marker}");
                let caret = selection.start + insert.len();
                self.apply(
                    Edit {
                        range: selection,
                        text: insert,
                        selection: caret..caret,
                    },
                    window,
                    cx,
                );
                true
            }
            live::Target::Heading(_) => false,
            _ => self.smart_key(smart_edit::enter, window, cx),
        }
    }

    /// Change the rows and columns of the table being edited, then edit
    /// the cell at `focus` (row, column).
    fn live_table_change(
        &mut self,
        change: smart_edit::TableChange,
        focus: (usize, usize),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(editable) = self.live_editable.clone() else {
            return;
        };
        let text = self.editor.read(cx).value();
        if let Some(edit) = smart_edit::change_table(&text, editable.range.start, change, focus) {
            self.apply(edit, window, cx);
        }
    }

    /// Undo or redo in Live Preview, a step of editing at a time.
    fn live_history(&mut self, redo: bool, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.live_editable.is_none() || !self.live_editor.focus_handle(cx).is_focused(window) {
            return false;
        }
        let Some(step) = (if redo {
            self.live_redo.pop()
        } else {
            self.live_undo.pop()
        }) else {
            return true;
        };
        let source = self.editor.read(cx).value();
        let (range, expected, replacement, at) = step.replay(redo);
        if source.get(range.clone()) != Some(expected) {
            self.live_typing = None;
            return true;
        }
        let utf16 = live::utf16_range(&source, &range);
        self.live_filling = true;
        self.editor.update(cx, |editor, cx| {
            editor.replace_text_in_range(Some(utf16), replacement, window, cx);
        });
        self.live_filling = false;
        if redo {
            self.live_undo.push(step);
        } else {
            self.live_redo.push(step);
        }
        let after = self.editor.read(cx).value();
        let at = floor_char_boundary(&after, at);
        self.live_open_at(at, window, cx);
        self.live_reveal(window, cx);
        true
    }

    /// Keep the caret in view, once the editor is drawn where it now is.
    fn live_reveal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.live_reveal_after(8, window, cx);
    }

    fn live_reveal_after(&mut self, frames: u8, window: &mut Window, cx: &mut Context<Self>) {
        let document = cx.entity().downgrade();
        window.on_next_frame(move |window, cx| {
            _ = document.update(cx, |this, cx| {
                let Some(caret) = this.live_editor.read(cx).caret_bounds() else {
                    if frames > 0 {
                        this.live_reveal_after(frames - 1, window, cx);
                    }
                    return;
                };
                let list = this.preview.read(cx).list_state().clone();
                let view = list.viewport_bounds();
                let margin = caret.size.height;
                let delta = if caret.top() < view.top() + margin {
                    caret.top() - view.top() - margin
                } else if caret.bottom() > view.bottom() - margin {
                    caret.bottom() - view.bottom() + margin
                } else {
                    return;
                };
                list.scroll_by(delta);
                cx.notify();
            });
        });
    }

    /// A click in Live Preview's rendered text edits what was clicked, at
    /// the character clicked; links are followed instead.
    fn live_click(&mut self, up_pos: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        let press = self.live_press.take();
        if self.live_editable.is_none() {
            live_log(format_args!(
                "[live_click] bail: live_editable is None (up={up_pos:?} press={press:?})"
            ));
            return;
        }
        if self.live_list_selection.is_some() || self.pending_list_drag.is_some() {
            live_log(format_args!("[live_click] bail: list selection active"));
            return;
        }
        if self
            .live_editor
            .update(cx, |editor, _| editor.take_control_press())
        {
            // A button of the editor's own.
            live_log(format_args!("[live_click] bail: control_press"));
            return;
        }
        if preview_ext::take_scrollbar_clicked() {
            live_log(format_args!("[live_click] bail: scrollbar_clicked"));
            return;
        }
        if crate::links::take_link_clicked() {
            // Keep typing where the caret was after following the link (or
            // after the dialog asking first, which gives focus back on
            // closing).
            live_log(format_args!("[live_click] bail: link_clicked"));
            self.live_editor
                .update(cx, |editor, cx| editor.focus(window, cx));
            return;
        }
        let Some(press) = press else {
            live_log(format_args!(
                "[live_click] bail: press is None (up={up_pos:?} editable={:?} bounds={:?})",
                self.live_editable.as_ref().map(|e| &e.target),
                self.live_editor.read(cx).debug_bounds()
            ));
            return;
        };
        if self.live_editor.read(cx).contains(press) {
            // The editor handles its own clicks.
            live_log(format_args!(
                "[live_click] bail: live_editor.contains({press:?}) bounds={:?}",
                self.live_editor.read(cx).debug_bounds()
            ));
            return;
        }
        let drag_px = (up_pos.x - press.x).abs().max((up_pos.y - press.y).abs());
        if drag_px > px(5.) {
            // Intentional drag (e.g. selecting text to copy or dragging a wide
            // formula's horizontal scrollbar): do not enter edit mode.
            live_log(format_args!(
                "[live_click] bail: drag drag_px={drag_px:?} sel={:?}",
                self.preview.read(cx).selected_source_range()
            ));
            return;
        }
        if let Some(range) = self.preview.read(cx).selected_source_range() {
            if range.is_empty() {
                self.preview
                    .update(cx, |preview, cx| preview.clear_selection(cx));
                self.live_open_at(range.start, window, cx);
                return;
            }
            // Stale selection (e.g. from earlier click inside a table): clear
            // it so a normal click always exits the previous block.
            live_log(format_args!(
                "[live_click] clear stale selection {range:?} drag_px={drag_px:?}"
            ));
            self.preview
                .update(cx, |preview, cx| preview.clear_selection(cx));
        }
        // The block under the click, which the preview lists one to a row.
        let source = self.editor.read(cx).value();
        let (blocks, editables) = self.live_index_for(&source);
        let list = self.preview.read(cx).list_state().clone();
        if list.item_count() != blocks.len() {
            live_log(format_args!(
                "[live_click] bail: list.item_count()={} != blocks.len()={}",
                list.item_count(),
                blocks.len()
            ));
            return;
        }
        let Some(ix) = (0..blocks.len()).find(|&ix| {
            list.bounds_for_item(ix)
                .is_some_and(|row| row.top() <= press.y && press.y < row.bottom())
        }) else {
            live_log(format_args!(
                "[live_click] bail: no row contains y={:?} (items={})",
                press.y,
                blocks.len()
            ));
            return;
        };
        let block = blocks[ix].clone();
        if self.live_state.focus().as_ref() == Some(&block)
            && let Some(hit) = self.live_editor.read(cx).locate_hit(press)
        {
            match hit {
                Hit::Offset(offset) => self.live_open_at(offset, window, cx),
                Hit::Object { start, .. } => {
                    self.live_open_object(&source, start, press, window, cx);
                }
            }
            return;
        }
        // Another block: open it drawn as the preview draws it, then put the
        // caret where the click landed once it's laid out.
        let Some(first) = editables
            .iter()
            .find(|editable| block.start <= editable.range.start && editable.range.end <= block.end)
            .cloned()
        else {
            live_log(format_args!(
                "[live_click] bail: no editable in block ix={ix} range={block:?}"
            ));
            return;
        };
        live_log(format_args!(
            "[live_click] open block ix={ix} target={:?} range={:?}",
            first.target, first.range
        ));
        let expected_origin = first.range.start;
        let caret = first.range.end;
        self.live_open(&source, first, caret..caret, window, cx);
        let expected_generation = self.live_editor.read(cx).generation();
        self.live_editor.update(cx, |editor, cx| editor.conceal(cx));
        self.live_place(press, expected_origin, expected_generation, 20, window, cx);
    }

    /// Open an object-holding sibling block (e.g. a list item containing
    /// inline math) and place the caret inside that block at `press`.
    fn live_open_object(
        &mut self,
        source: &SharedString,
        start: usize,
        press: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (blocks, editables) = self.live_index_for(source);
        let editable = live::editable_at_in(source, &blocks, &editables, start);
        let expected_origin = editable.range.start;
        let caret = editable.range.end;
        self.live_open(source, editable, caret..caret, window, cx);
        let expected_generation = self.live_editor.read(cx).generation();
        self.live_editor.update(cx, |editor, cx| editor.conceal(cx));
        self.live_place_in(press, expected_origin, expected_generation, 20, window, cx);
    }

    /// Once what was opened for a click is laid out, edit it where `press`
    /// landed. Tries for `frames` frames, as the preview parses again first.
    fn live_place(
        &mut self,
        press: Point<Pixels>,
        expected_origin: usize,
        expected_generation: u64,
        frames: u8,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let document = cx.entity().downgrade();
        window.on_next_frame(move |window, cx| {
            _ = document.update(cx, |this, cx| {
                let editor = this.live_editor.read(cx);
                if editor.origin() != expected_origin || editor.generation() != expected_generation
                {
                    return;
                }
                let hit = editor.locate_hit(press);
                match hit {
                    Some(Hit::Offset(offset)) => this.live_open_at(offset, window, cx),
                    Some(Hit::Object { start, .. }) => {
                        let source = this.editor.read(cx).value();
                        this.live_open_object(&source, start, press, window, cx);
                    }
                    None if frames > 0 => this.live_place(
                        press,
                        expected_origin,
                        expected_generation,
                        frames - 1,
                        window,
                        cx,
                    ),
                    None => {
                        // Never laid out: just show it.
                        let at = this
                            .live_editable
                            .as_ref()
                            .map(|editable| editable.range.end);
                        if let Some(at) = at {
                            this.live_open_at(at, window, cx);
                        }
                    }
                }
            });
        });
    }

    /// Place the caret inside the already-chosen block starting at
    /// `expected_origin`, never jumping back to another sibling.
    fn live_place_in(
        &mut self,
        press: Point<Pixels>,
        expected_origin: usize,
        expected_generation: u64,
        frames: u8,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let document = cx.entity().downgrade();
        window.on_next_frame(move |window, cx| {
            _ = document.update(cx, |this, cx| {
                let editor = this.live_editor.read(cx);
                if editor.origin() != expected_origin || editor.generation() != expected_generation
                {
                    return;
                }
                let offset = editor.text_bounds().and_then(|_| editor.offset_at(press));
                match offset {
                    Some(local) => {
                        this.live_open_at(expected_origin + local, window, cx);
                    }
                    None if frames > 0 => this.live_place_in(
                        press,
                        expected_origin,
                        expected_generation,
                        frames - 1,
                        window,
                        cx,
                    ),
                    None => {
                        let at = this
                            .live_editable
                            .as_ref()
                            .map(|editable| editable.range.end);
                        if let Some(at) = at {
                            this.live_open_at(at, window, cx);
                        }
                    }
                }
            });
        });
    }

    // ---------------------------------------------------------------------
    // Editing

    fn shows_editor(cx: &App) -> bool {
        let settings = AppSettings::get(cx);
        settings.focus_mode || settings.layout.shows_editor()
    }

    fn shows_preview(cx: &App) -> bool {
        let settings = AppSettings::get(cx);
        !settings.focus_mode
            && matches!(
                settings.layout,
                Layout::Split | Layout::Preview | Layout::Live
            )
    }

    fn apply(&mut self, edit: Edit, window: &mut Window, cx: &mut Context<Self>) {
        let selection = edit.selection.clone();
        if self.live_editable.is_some() {
            let text = self.editor.read(cx).value();
            if let Some(removed) = text.get(edit.range.clone()) {
                self.live_push_undo(LiveUndoStep {
                    range: edit.range.clone(),
                    removed: removed.to_string(),
                    inserted: edit.text.clone(),
                    caret_before: edit.range.start,
                    caret_after: selection.end,
                });
            }
            self.live_typing = None;
        }
        self.editor.update(cx, |editor, cx| {
            editor.set_selected_range(edit.range.clone(), cx);
            editor.replace(edit.text, window, cx);
            editor.set_selected_range(edit.selection, cx);
        });
        if self.live_editable.is_some() {
            let source = self.editor.read(cx).value();
            let (blocks, editables) = self.live_index_for(&source);
            let editable = live::editable_at_in(&source, &blocks, &editables, selection.end);
            self.live_open(&source, editable, selection, window, cx);
            self.live_reveal(window, cx);
        }
    }

    fn editing_selection(&self, text_len: usize, cx: &App) -> Range<usize> {
        if let Some(range) = self.live_list_range() {
            return range.start.min(text_len)..range.end.min(text_len);
        }
        match &self.live_editable {
            Some(editable) => {
                let selection = self.live_editor.read(cx).selected_range();
                let at = |offset: usize| (editable.range.start + offset).min(text_len);
                at(selection.start)..at(selection.end)
            }
            None => self.editor.read(cx).selected_range(),
        }
    }

    /// The document's text and the selection editing applies to: in Live
    /// Preview, the block editor's, placed in the document.
    fn editing(&self, cx: &App) -> (SharedString, Range<usize>) {
        let text = self.editor.read(cx).value();
        let selection = self.editing_selection(text.len(), cx);
        (text, selection)
    }

    /// Run a formatting command on the selection.
    pub fn apply_edit(
        &mut self,
        build: impl FnOnce(&str, Range<usize>) -> Edit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !Self::shows_editor(cx) && !self.is_large_protected() && self.live_editable.is_none() {
            return;
        }
        let (text, selection) = self.editing(cx);
        let edit = build(&text, selection);
        self.apply(edit, window, cx);
        if self.live_editable.is_none() {
            self.editor
                .update(cx, |editor, cx| editor.focus(window, cx));
        }
    }

    pub fn inline(&mut self, style: format::Inline, window: &mut Window, cx: &mut Context<Self>) {
        self.apply_edit(
            |text, selection| format::toggle_inline(text, selection, style),
            window,
            cx,
        );
    }

    pub fn block(&mut self, style: format::Block, window: &mut Window, cx: &mut Context<Self>) {
        self.apply_edit(
            |text, selection| format::toggle_block(text, selection, style),
            window,
            cx,
        );
    }

    pub fn tidy_table(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (text, selection) = self.editing(cx);
        match smart_edit::tidy_table(&text, selection) {
            Some(edit) => self.apply(edit, window, cx),
            None => cx.emit(DocumentEvent::Notify(tr!("table.no_table"))),
        }
    }

    /// Enter, Tab and Shift-Tab in the editor: continue lists, nest items,
    /// move between table cells. Returns whether the key was handled.
    fn smart_key(
        &mut self,
        assist: impl FnOnce(&str, Range<usize>) -> Option<Edit>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let focused = match self.live_editable {
            Some(_) => self.live_editor.focus_handle(cx).is_focused(window),
            None => self.editor.focus_handle(cx).is_focused(window),
        };
        if !focused {
            return false;
        }
        let (text, selection) = self.editing(cx);
        let Some(edit) = assist(&text, selection) else {
            return false;
        };
        self.apply(edit, window, cx);
        true
    }

    /// Paste images as files next to the document, and URLs over selected
    /// text as links. Returns whether the paste was handled.
    fn paste(&mut self, item: &ClipboardItem, window: &mut Window, cx: &mut Context<Self>) -> bool {
        for entry in item.entries() {
            match entry {
                ClipboardEntry::Image(image) => {
                    let bytes = image.bytes.clone();
                    let extension = image.format.extension();
                    self.insert_images(vec![ImageSource::Bytes(bytes, extension)], window, cx);
                    return true;
                }
                ClipboardEntry::ExternalPaths(paths) => {
                    let images: Vec<_> = paths
                        .paths()
                        .iter()
                        .filter(|path| is_image_path(path))
                        .map(|path| ImageSource::File(path.clone()))
                        .collect();
                    if !images.is_empty() {
                        self.insert_images(images, window, cx);
                        return true;
                    }
                }
                ClipboardEntry::String(string) => {
                    let (text, selection) = self.editing(cx);
                    if let Some(edit) = smart_edit::paste_link(&text, selection, string.text()) {
                        self.apply(edit, window, cx);
                        return true;
                    }
                }
            }
        }
        false
    }

    /// Insert dropped image files at the caret.
    pub fn drop_images(&mut self, paths: &[PathBuf], window: &mut Window, cx: &mut Context<Self>) {
        let images = paths
            .iter()
            .filter(|path| is_image_path(path))
            .map(|path| ImageSource::File(path.clone()))
            .collect();
        self.insert_images(images, window, cx);
    }

    /// Store images in the document's image folder (files already beside
    /// the document are linked where they are) and link them at the caret.
    fn insert_images(
        &mut self,
        images: Vec<ImageSource>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(dir) = self.dir() else {
            cx.emit(DocumentEvent::Notify(tr!("image.save_first")));
            return;
        };
        let folder = AppSettings::get(cx).image_folder.clone();
        let stem = self
            .path
            .as_ref()
            .and_then(|path| path.file_stem())
            .map(|stem| stem.to_string_lossy().to_string())
            .unwrap_or_else(|| "image".to_string());
        let mut links = Vec::new();
        for image in images {
            match store_image(&image, &dir, &folder, &stem) {
                Ok((relative, alt)) => links.push((relative, alt)),
                Err(err) => {
                    cx.emit(DocumentEvent::Notify(tr!("image.failed", error = err)));
                }
            }
        }
        if links.is_empty() {
            return;
        }
        let text = self.editor.read(cx).value();
        let caret = self.editor.read(cx).selected_range();
        let mut markdown = String::new();
        for (ix, (relative, alt)) in links.iter().enumerate() {
            if ix > 0 {
                markdown.push('\n');
            }
            let offset = if ix == 0 { caret.start } else { 0 };
            markdown.push_str(&smart_edit::image_markdown(
                if ix == 0 { &text } else { "" },
                offset,
                relative,
                alt,
            ));
        }
        let end = caret.start + markdown.len();
        self.apply(
            Edit {
                range: caret,
                text: markdown,
                selection: end..end,
            },
            window,
            cx,
        );
        self.editor
            .update(cx, |editor, cx| editor.focus(window, cx));
    }

    // ---------------------------------------------------------------------
    // Navigation

    /// Show the heading a link's `#anchor` names, once the outline is known.
    pub fn reveal_anchor(&mut self, anchor: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.hibernated {
            self.set_active(true, window, cx);
        } else {
            self.sync_preview_content(cx);
        }
        if self.analysis_task.is_some() {
            self.pending_anchor = Some(anchor.to_string());
            return;
        }
        match crate::links::find_heading(&self.analysis.outline, anchor) {
            Some(ix) => self.reveal_heading(ix, window, cx),
            None => cx.emit(DocumentEvent::Notify(tr!(
                "links.no_heading",
                name = self.name(),
                anchor = anchor
            ))),
        }
    }

    pub fn reveal_heading(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(heading) = self.analysis.outline.get(ix).cloned() else {
            return;
        };
        if Self::shows_editor(cx) {
            // The editor places the heading exactly; the preview follows it.
            self.set_scroll_driver(ScrollDriver::Editor);
            self.editor.update(cx, |editor, cx| {
                editor.set_cursor_position(
                    gpui_kit::component::input::Position::new(heading.line as u32, 0),
                    window,
                    cx,
                );
            });
            // Revealing the caret scrolls just far enough to show it, often
            // leaving the heading at the bottom edge. Once that frame is laid
            // out, scroll the heading to the top of the editor instead.
            let editor = self.editor.clone();
            window.on_next_frame(move |_, cx| {
                editor.update(cx, |editor, cx| {
                    let Some((caret, _)) = editor.cursor_layout() else {
                        return;
                    };
                    // Caret bounds are laid out before scrolling, so they
                    // are content positions measured from the input's top.
                    let offset = editor.scroll_offset();
                    let target = (editor.input_bounds().top() - caret.top()).min(px(0.));
                    editor.set_scroll_offset(point(offset.x, target), cx);
                });
            });
        }
        if Self::shows_preview(cx)
            && let Some((block, _)) = self.analysis.blocks.block_at_line(heading.line as f32)
        {
            self.saved_preview_scroll = None;
            self.preview.update(cx, |preview, cx| {
                preview.list_state().scroll_to(ListOffset {
                    item_ix: block,
                    offset_in_item: px(0.),
                });
                cx.notify();
            });
            self.flash_heading_block(block, cx);
        }
    }

    /// Briefly highlight `block` in the preview after an Outline jump so the
    /// user sees clearly where they landed in Split, Preview, and Live modes.
    fn flash_heading_block(&mut self, block: usize, cx: &mut Context<Self>) {
        self.heading_flash_seq = self.heading_flash_seq.wrapping_add(1);
        let token = self.heading_flash_seq;
        self.heading_flash = Some((block, token, 1.0));
        cx.notify();
        self.heading_flash_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(650))
                .await;
            const STEPS: usize = 12;
            for step in 1..=STEPS {
                let alpha = 1.0 - (step as f32 / STEPS as f32);
                let alive = this
                    .update(cx, |this, cx| {
                        if this.heading_flash.map(|(_, t, _)| t) != Some(token) {
                            return false;
                        }
                        if step == STEPS {
                            this.heading_flash = None;
                            this.heading_flash_task = None;
                        } else {
                            this.heading_flash = Some((block, token, alpha));
                        }
                        cx.notify();
                        true
                    })
                    .unwrap_or(false);
                if !alive {
                    return;
                }
                cx.background_executor()
                    .timer(Duration::from_millis(85))
                    .await;
            }
        }));
    }

    /// The outline entry the caret is in (the last heading above it).
    pub fn current_heading(&self, cx: &App) -> Option<usize> {
        let editor = self.editor.read(cx);
        let line = if Self::shows_editor(cx) {
            editor.cursor_position().line as usize
        } else {
            let top = if self.preview_stale {
                self.saved_preview_scroll.unwrap_or(ListOffset {
                    item_ix: 0,
                    offset_in_item: px(0.),
                })
            } else {
                self.preview.read(cx).list_state().logical_scroll_top()
            };
            self.analysis
                .blocks
                .line_at_block(top.item_ix, 0.)
                .map_or(0, |line| line as usize)
        };
        self.analysis
            .outline
            .iter()
            .rposition(|heading| heading.line <= line)
    }

    // ---------------------------------------------------------------------
    // Scroll sync

    fn set_scroll_driver(&mut self, driver: ScrollDriver) {
        if self.scroll_driver != driver {
            self.scroll_driver = driver;
            // A pending jump belongs to the pane that stopped driving.
            self.editor_scroll_target = None;
        }
    }

    fn syncs_scrolling(&self, cx: &App) -> bool {
        let settings = AppSettings::get(cx);
        settings.scroll_sync && settings.layout == Layout::Split && !settings.focus_mode
    }

    /// Scroll the preview to the block at the top of the editor.
    ///
    /// Runs when the editor scrolls or the document's structure changes. While
    /// the preview drives, it only records where the editor is, so the
    /// editor's catching up is not mistaken for the user scrolling it.
    fn sync_preview(&mut self, force: bool, cx: &mut Context<Self>) {
        if self.hibernated || self.preview_stale || !self.syncs_scrolling(cx) {
            return;
        }
        let editor = self.editor.read(cx);
        let Some(rows) = editor.visible_row_range() else {
            return;
        };
        let offset_y = editor.scroll_offset().y;
        let position = (rows.start, offset_y);
        if self.scroll_driver != ScrollDriver::Editor {
            self.synced_editor_scroll = Some(position);
            return;
        }
        if !force && self.synced_editor_scroll == Some(position) {
            return;
        }
        self.synced_editor_scroll = Some(position);

        let list = self.preview.read(cx).list_state().clone();
        let count = list.item_count();
        self.synced_preview_rows = count;
        if count == 0 {
            return;
        }

        if offset_y >= px(-0.5) {
            list.scroll_to(ListOffset {
                item_ix: 0,
                offset_in_item: px(0.),
            });
        } else if self.analysis.blocks.len() == count
            && let Some((ix, fraction)) = self.analysis.blocks.block_at_line(rows.start as f32)
        {
            // Rows above the scroll top report no bounds, so land on the row
            // first, then measure it for the offset inside.
            list.scroll_to(ListOffset {
                item_ix: ix,
                offset_in_item: px(0.),
            });
            let height = list
                .bounds_for_item(ix)
                .map_or(px(0.), |bounds| bounds.size.height);
            list.scroll_to(ListOffset {
                item_ix: ix,
                offset_in_item: height * fraction,
            });
        } else {
            // The structure is still being analyzed: approximate by position.
            let lines = self.analysis.stats.lines.max(1) as f32;
            let fraction = (rows.start as f32 / lines).clamp(0., 1.);
            let max = list.max_offset_for_scrollbar().y;
            list.set_offset_from_scrollbar(point(px(0.), -(max * fraction)));
        }
        self.synced_preview_scroll = Some(list.logical_scroll_top());
        self.preview.update(cx, |_, cx| cx.notify());
    }

    /// Scroll the editor to the source of the block at the top of the
    /// preview. Runs after every frame the preview paints, so it catches
    /// wheel, trackpad, scrollbar and keyboard scrolling alike.
    fn sync_editor(&mut self, cx: &mut Context<Self>) {
        if self.hibernated
            || self.preview_stale
            || !self.syncs_scrolling(cx)
            || self.scroll_driver != ScrollDriver::Preview
        {
            return;
        }
        let list = self.preview.read(cx).list_state().clone();
        let top = list.logical_scroll_top();
        let moved = self.synced_preview_scroll.is_none_or(|synced| {
            synced.item_ix != top.item_ix
                || (synced.offset_in_item - top.offset_in_item).abs() > px(0.5)
        });
        if moved {
            self.synced_preview_scroll = Some(top);
            let blocks = &self.analysis.blocks;
            let line = if top.item_ix == 0 && top.offset_in_item <= px(0.5) {
                Some(0.)
            } else if blocks.len() == list.item_count() {
                // The top row is at the scroll top, so its bounds are known.
                let height = list
                    .bounds_for_item(top.item_ix)
                    .map_or(px(0.), |bounds| bounds.size.height);
                let fraction = if height > px(0.) {
                    top.offset_in_item / height
                } else {
                    0.
                };
                blocks.line_at_block(top.item_ix, fraction)
            } else {
                let max = list.max_offset_for_scrollbar().y;
                let scrolled = -list.scroll_px_offset_for_scrollbar().y;
                let fraction = if max > px(0.) { scrolled / max } else { 0. };
                Some(fraction.clamp(0., 1.) * self.analysis.stats.lines as f32)
            };
            self.editor_scroll_target = line.map(|line| EditorScrollTarget { line, attempts: 0 });
        }
        self.scroll_editor_to_target(cx);
    }

    /// Move the editor toward [`Self::editor_scroll_target`]: exactly when
    /// the target line is laid out, by estimate otherwise.
    fn scroll_editor_to_target(&mut self, cx: &mut Context<Self>) {
        let Some(mut target) = self.editor_scroll_target else {
            return;
        };
        let mut landed = false;
        self.editor.update(cx, |editor, cx| {
            let Some(rows) = editor.visible_row_range() else {
                return;
            };
            let text = editor.text();
            let last_line = text.lines_len().saturating_sub(1);
            let line = (target.line.max(0.).floor() as usize).min(last_line);
            let within_line = (target.line - line as f32).clamp(0., 1.);
            let line_range = text.line_start_offset(line)..text.line_end_offset(line);
            let offset = editor.scroll_offset();

            let desired = match (editor.range_to_bounds(&line_range), editor.text_bounds()) {
                (Some(line_bounds), Some(text_bounds)) => {
                    // Content position of the line: measured from the text
                    // origin, which moves with the scroll offset.
                    landed = true;
                    let top = line_bounds.top() - text_bounds.top();
                    -(top + line_bounds.size.height * within_line)
                }
                _ => {
                    // Off screen: estimate from the lines visible now.
                    let visible_lines = rows.len().max(1) as f32;
                    let per_line = editor.input_bounds().size.height / visible_lines;
                    offset.y - per_line * (line as f32 + within_line - rows.start as f32)
                }
            };
            let desired = desired.min(px(0.));
            if (desired - offset.y).abs() > px(0.5) {
                editor.set_scroll_offset(point(offset.x, desired), cx);
            }
        });
        target.attempts += 1;
        self.editor_scroll_target =
            (!landed && target.attempts < MAX_EDITOR_SCROLL_ATTEMPTS).then_some(target);
    }

    // ---------------------------------------------------------------------
    // Rendering

    fn render_large_doc_banner(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let accent = theme.warning;
        h_flex()
            .id("large-doc-banner")
            .w_full()
            .flex_shrink_0()
            .items_center()
            .justify_between()
            .gap_3()
            .px_4()
            .py(px(6.))
            .bg(accent.opacity(0.10))
            .border_b_1()
            .border_color(accent.opacity(0.30))
            .child(
                h_flex()
                    .min_w_0()
                    .items_center()
                    .gap_2()
                    .text_xs()
                    .text_color(theme.foreground)
                    .child(
                        Icon::new(IconName::TriangleAlert)
                            .small()
                            .text_color(accent),
                    )
                    .child(tr!("large_doc.notice")),
            )
            .child(
                Button::new("large-doc-render-preview")
                    .label(tr!("large_doc.render_preview"))
                    .xsmall()
                    .outline()
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.enable_large_preview(window, cx);
                    })),
            )
    }

    fn render_editor(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let document = cx.weak_entity();
        let pane_width = self.pane_width(self.editor_width, window, cx);
        let width_rems = self.column_width_rems(cx);
        let inset = column_inset(pane_width, width_rems, cx);
        let focus_mode = AppSettings::get(cx).focus_mode;
        let measured = !self.is_split(cx) || self.editor_width > px(0.);
        let (menu_document, paste_document) = (document.clone(), document.clone());
        div()
            .id("editor-pane")
            .size_full()
            .relative()
            .bg(cx.theme().background)
            .font_family(cx.theme().mono_font_family.clone())
            // The margins beside the text column belong to the editor too:
            // the editor handles the wheel over its text, this handles the
            // rest so the whole pane scrolls.
            .on_mouse_move(cx.listener(|this, _: &MouseMoveEvent, _, _| {
                this.set_scroll_driver(ScrollDriver::Editor)
            }))
            .capture_key_down(cx.listener(|this, _: &KeyDownEvent, _, _| {
                this.set_scroll_driver(ScrollDriver::Editor)
            }))
            .capture_any_mouse_down(cx.listener(|this, event: &MouseDownEvent, window, cx| {
                if event.button == MouseButton::Middle
                    && this.auto_scroll.is_none()
                    && this.column_drag.is_none()
                {
                    this.start_auto_scroll(event.position, ScrollDriver::Editor, window, cx);
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, action: &Enter, window, cx| {
                if !action.secondary
                    && !action.shift
                    && this.smart_key(smart_edit::enter, window, cx)
                {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &IndentInline, window, cx| {
                let handled = this.smart_key(
                    |text, selection| {
                        smart_edit::table_tab(text, selection.clone(), false)
                            .or_else(|| smart_edit::indent(text, selection))
                    },
                    window,
                    cx,
                );
                if handled {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &OutdentInline, window, cx| {
                let handled = this.smart_key(
                    |text, selection| {
                        smart_edit::table_tab(text, selection.clone(), true)
                            .or_else(|| smart_edit::outdent(text, selection))
                    },
                    window,
                    cx,
                );
                if handled {
                    cx.stop_propagation();
                }
            }))
            .on_scroll(cx.listener(|this, event: &ScrollEvent, window, cx| {
                this.set_scroll_driver(ScrollDriver::Editor);
                this.editor.update(cx, |editor, cx| {
                    let line_height = editor.line_height().unwrap_or(window.line_height());
                    let delta = event.delta.pixel_delta(line_height);
                    let offset = editor.scroll_offset();
                    editor.set_scroll_offset(point(offset.x, offset.y + delta.y), cx);
                });
            }))
            .child(
                Editor::new(&self.editor)
                    .h_full()
                    .text_size(rems(if focus_mode { 1. } else { 0.875 }))
                    .line_height(rems(if focus_mode { 1.75 } else { 1.5 }))
                    .border_0()
                    .rounded_none()
                    .pl(inset)
                    .pr(inset)
                    .pt(if focus_mode { rems(4.) } else { rems(1.) })
                    .aria_label(tr!("editor.aria"))
                    .context_menu(move |menu, _, cx| {
                        menu_document
                            .read_with(cx, |this, cx| this.context_menu(NativeMenu::new(), cx))
                            .unwrap_or(menu)
                    })
                    .on_paste(move |item, window, cx| {
                        paste_document
                            .update(cx, |this, cx| this.paste(item, window, cx))
                            .unwrap_or(false)
                    }),
            )
            .child(self.render_column_handles("editor", pane_width, inset, measured, cx))
            .on_prepaint(move |bounds, _, cx| {
                // Notifying mid-frame can be lost; update once the frame is done.
                cx.defer(move |cx| {
                    _ = document.update(cx, |this, cx| {
                        if (this.editor_width - bounds.size.width).abs() >= px(1.) {
                            this.editor_width = bounds.size.width;
                            cx.notify();
                        }
                    });
                });
            })
    }

    fn render_preview(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let document = cx.weak_entity();
        let base_dir = self.dir().map(Arc::<Path>::from);
        self.preview_env.set_base_dir(base_dir.clone());
        let local_images = self.preview_env.local_images();
        let pane_width = self.pane_width(self.preview_width, window, cx);
        let width_rems = self.column_width_rems(cx);
        let inset = column_inset(pane_width, width_rems, cx);
        let measured = !self.is_split(cx) || self.preview_width > px(0.);
        crate::html_inline::set_column_width(f32::from(pane_width - inset * 2.));
        let is_empty = self.source.trim().is_empty();
        let preview_menu = self.preview.clone();

        div()
            .id("preview-pane")
            .size_full()
            .relative()
            .bg(cx.theme().background)
            // Let the margins beside the text column scroll the preview; the
            // list scrolls itself when the pointer is over its viewport.
            .on_mouse_move(cx.listener(|this, _: &MouseMoveEvent, _, _| {
                this.set_scroll_driver(ScrollDriver::Preview)
            }))
            .capture_key_down(cx.listener(|this, _: &KeyDownEvent, _, _| {
                this.set_scroll_driver(ScrollDriver::Preview)
            }))
            .capture_any_mouse_down(
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    if event.button == MouseButton::Middle
                        && this.auto_scroll.is_none()
                        && this.column_drag.is_none()
                        && !is_empty
                    {
                        this.start_auto_scroll(event.position, ScrollDriver::Preview, window, cx);
                        cx.stop_propagation();
                    }
                }),
            )
            .on_scroll(cx.listener(|this, event: &ScrollEvent, window, cx| {
                this.set_scroll_driver(ScrollDriver::Preview);
                let list = this.preview.read(cx).list_state().clone();
                if list.viewport_bounds().contains(&event.position) {
                    return;
                }
                let delta = event.delta.pixel_delta(window.line_height());
                list.scroll_by(-delta.y);
                this.preview.update(cx, |_, cx| cx.notify());
            }))
            .child(
                TextView::new(&self.preview)
                    .size_full()
                    .scrollable(true)
                    .selectable(true)
                    .markdown_extensions(self.markdown_extensions.clone())
                    .pl(inset)
                    .pr(inset)
                    .py_8()
                    .image_source(move |url| {
                        images::resolve_tracked(url, base_dir.as_deref(), &local_images)
                    })
                    .code_block_actions(|code_block, _, _| {
                        Clipboard::new("copy-code").value(code_block.code())
                    })
                    .on_link_click(crate::links::on_click),
            )
            .when_some(self.heading_flash, |this, (block, _, alpha)| {
                let list = self.preview.read(cx).list_state().clone();
                let accent = cx.theme().primary;
                this.child(
                    gpui_kit::canvas(
                        |_, _, _| {},
                        move |canvas_bounds, _, window, _| {
                            let Some(row) = list.bounds_for_item(block) else {
                                return;
                            };
                            let viewport = list.viewport_bounds();
                            let top = row.top().max(viewport.top());
                            let bottom = row.bottom().min(viewport.bottom());
                            if bottom <= top {
                                return;
                            }
                            // `row` and `viewport` already include `TextView`'s
                            // horizontal `inset` padding, so expand slightly
                            // around `row` and clamp to the outer pane bounds.
                            let left = (row.left() - px(10.)).max(canvas_bounds.left());
                            let right = (row.right() + px(10.)).min(canvas_bounds.right());
                            let bar_top = (top - px(2.)).max(viewport.top());
                            let bar_bottom = (bottom + px(2.)).min(viewport.bottom());
                            let highlight = gpui_kit::Bounds::from_corners(
                                point(left, bar_top),
                                point(right, bar_bottom),
                            );
                            window.paint_quad(gpui_kit::fill(
                                highlight,
                                accent.opacity(0.16 * alpha),
                            ));
                            let bar = gpui_kit::Bounds::new(
                                point(left, bar_top),
                                gpui_kit::size(px(3.), (bar_bottom - bar_top).max(px(0.))),
                            );
                            window.paint_quad(gpui_kit::fill(bar, accent.opacity(0.85 * alpha)));
                        },
                    )
                    .absolute()
                    .inset_0(),
                )
            })
            .when(is_empty, |this| {
                this.child(
                    v_flex()
                        .absolute()
                        .inset_0()
                        .items_center()
                        .justify_center()
                        .gap_1()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child(
                            div()
                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                .text_color(cx.theme().foreground)
                                .child(tr!("preview.empty_title")),
                        )
                        .child(tr!("preview.empty_body")),
                )
            })
            .on_prepaint(move |bounds, _, cx| {
                // Notifying mid-frame can be lost; update once the frame is done.
                cx.defer(move |cx| {
                    _ = document.update(cx, |this, cx| {
                        if (this.preview_width - bounds.size.width).abs() >= px(1.) {
                            this.preview_width = bounds.size.width;
                            cx.notify();
                        }
                        this.sync_editor(cx);
                    });
                });
            })
            .child(self.render_column_handles("preview", pane_width, inset, measured, cx))
            .context_menu(move |menu, _, cx| {
                // Snapshot selection at menu build time: clicking a PopupMenuItem
                // runs capture-phase mouse-down that may clear selection first.
                let (selected, preview_focus) = {
                    let preview = preview_menu.read(cx);
                    (preview.selected_text(), preview.focus_handle().clone())
                };
                let has_selection = !selected.is_empty();
                let copy_item = PopupMenuItem::new(tr!("menu.copy"))
                    .disabled(!has_selection)
                    .action(Box::new(Copy))
                    .on_click(move |_, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(selected.clone()));
                    });
                let menu = menu.action_context(preview_focus).item(copy_item);
                if Self::is_live(cx) {
                    menu.separator().menu(tr!("menu.find"), Box::new(Search))
                } else {
                    menu.menu(tr!("menu.select_all"), Box::new(SelectAll))
                        .separator()
                        .menu(tr!("menu.find"), Box::new(Search))
                }
            })
    }

    /// Live Preview: the preview, editing in place. Keys at the edges of the
    /// block being edited move between blocks, and clicks open the block
    /// clicked.
    fn render_live(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let content = if self.source.trim().is_empty() {
            // No blocks for the editor to stand in for.
            let document = cx.weak_entity();
            let pane_width = self.pane_width(self.preview_width, window, cx);
            let width_rems = self.column_width_rems(cx);
            let inset = column_inset(pane_width, width_rems, cx);
            let measured = self.preview_width > px(0.) || !self.is_split(cx);
            crate::html_inline::set_column_width(f32::from(pane_width - inset * 2.));
            let live_focus = self.live_editor.focus_handle(cx);
            div()
                .id("live-empty-pane")
                .relative()
                .size_full()
                .bg(cx.theme().background)
                .pl(inset)
                .pr(inset)
                .py_8()
                .context_menu(move |menu, _, _| {
                    menu.action_context(live_focus.clone())
                        .menu(tr!("menu.paste"), Box::new(Paste))
                        .separator()
                        .menu(tr!("menu.find"), Box::new(Search))
                })
                .child(self.live_editor.clone())
                .child(self.render_column_handles("live-empty", pane_width, inset, measured, cx))
                .on_prepaint(move |bounds, _, cx| {
                    cx.defer(move |cx| {
                        _ = document.update(cx, |this, cx| {
                            if (this.preview_width - bounds.size.width).abs() >= px(1.) {
                                this.preview_width = bounds.size.width;
                                cx.notify();
                            }
                        });
                    });
                })
                .into_any_element()
        } else {
            self.render_preview(window, cx).into_any_element()
        };
        div()
            .id("live-pane")
            .size_full()
            .capture_action(cx.listener(|this, _: &MoveUp, window, cx| {
                if this.live_move(live::Direction::Up, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &MoveDown, window, cx| {
                if this.live_move(live::Direction::Down, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &MoveLeft, window, cx| {
                if this.live_move(live::Direction::Left, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &MoveRight, window, cx| {
                if this.live_move(live::Direction::Right, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &SelectUp, window, cx| {
                if this.live_select_extend(live::Direction::Up, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &SelectDown, window, cx| {
                if this.live_select_extend(live::Direction::Down, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &SelectLeft, window, cx| {
                if this.live_select_extend(live::Direction::Left, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &SelectRight, window, cx| {
                if this.live_select_extend(live::Direction::Right, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &SelectAll, _, cx| {
                if let Some(sel) = this.live_list_selection.clone() {
                    this.set_live_list_selection(
                        Some(LiveListSelection {
                            anchor: sel.block.start,
                            head: sel.block.end,
                            goal_x: None,
                            block: sel.block,
                        }),
                        cx,
                    );
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &Copy, _, cx| {
                if this.live_copy_list_selection(cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &Cut, window, cx| {
                if this.live_cut_list_selection(window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &Paste, window, cx| {
                if this.live_paste_list_selection(window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &MoveToStart, window, cx| {
                if this.live_list_range().is_some() {
                    this.live_collapse_list_selection(false, window, cx);
                    cx.stop_propagation();
                } else if this.live_document_edge(false, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &MoveToEnd, window, cx| {
                if this.live_list_range().is_some() {
                    this.live_collapse_list_selection(true, window, cx);
                    cx.stop_propagation();
                } else if this.live_document_edge(true, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &MoveHome, window, cx| {
                if this.live_collapse_list_selection(false, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &MoveEnd, window, cx| {
                if this.live_collapse_list_selection(true, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &MoveToStartOfLine, window, cx| {
                if this.live_collapse_list_selection(false, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &MoveToEndOfLine, window, cx| {
                if this.live_collapse_list_selection(true, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &MoveToPreviousWord, window, cx| {
                if this.live_collapse_list_selection(false, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &MoveToNextWord, window, cx| {
                if this.live_collapse_list_selection(true, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &SelectToStartOfLine, window, cx| {
                if this.live_select_list_boundary(false, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &SelectToEndOfLine, window, cx| {
                if this.live_select_list_boundary(true, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &SelectToStart, window, cx| {
                if this.live_select_list_boundary(false, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &SelectToEnd, window, cx| {
                if this.live_select_list_boundary(true, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &SelectToPreviousWordStart, window, cx| {
                if this.live_select_list_word(false, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &SelectToNextWordEnd, window, cx| {
                if this.live_select_list_word(true, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &IndentInline, window, cx| {
                // A list item nests as a whole, from any of its lines.
                let item = this.live_item_line(cx);
                let handled = this.smart_key(
                    |text, selection| {
                        let lines = item.unwrap_or(selection.start)..selection.end;
                        smart_edit::table_tab(text, selection.clone(), false)
                            .or_else(|| smart_edit::indent(text, lines))
                    },
                    window,
                    cx,
                );
                if handled {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &OutdentInline, window, cx| {
                let item = this.live_item_line(cx);
                let handled = this.smart_key(
                    |text, selection| {
                        let lines = item.unwrap_or(selection.start)..selection.end;
                        smart_edit::table_tab(text, selection.clone(), true)
                            .or_else(|| smart_edit::outdent(text, lines))
                    },
                    window,
                    cx,
                );
                if handled {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &Backspace, window, cx| {
                if this.live_delete_list_selection(window, cx) || this.live_join(true, window, cx)
                {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &Delete, window, cx| {
                if this.live_delete_list_selection(window, cx) || this.live_join(false, window, cx)
                {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &Undo, window, cx| {
                if this.live_history(false, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &Redo, window, cx| {
                if this.live_history(true, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, action: &Enter, window, cx| {
                if !action.secondary && !action.shift && this.live_enter(window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_any_mouse_down(cx.listener(|this, event: &MouseDownEvent, _, cx| {
                if event.button != MouseButton::Left {
                    return;
                }
                preview_ext::clear_scrollbar_clicked();
                if this.column_drag.is_some() {
                    this.live_press = None;
                    this.live_press_list_block = None;
                    return;
                }
                let inside = this.live_editor.read(cx).contains(event.position);
                let bounds = this.live_editor.read(cx).debug_bounds();
                let source = this.live_source_snapshot(cx);
                let list_block = this.live_list_block_at_point(event.position, &source, cx);
                let table_active = this
                    .live_editable
                    .as_ref()
                    .is_some_and(|e| matches!(e.target, live::Target::Cell { .. }));
                live_log(format_args!(
                    "[live_down] pos={:?} inside={inside} bounds={bounds:?} editable={:?} list={list_block:?}",
                    event.position,
                    this.live_editable.as_ref().map(|e| &e.target)
                ));
                if !event.modifiers.shift {
                    this.cancel_pending_list_drag(cx);
                    this.live_list_dragging = false;
                    if this.live_list_selection.is_some() {
                        this.set_live_list_selection(None, cx);
                    }
                } else if let Some(sel) = this.live_list_selection.clone() {
                    if list_block.as_ref() == Some(&sel.block)
                        && this.live_state.focus().as_ref() == Some(&sel.block)
                    {
                        let (_, editables) = this.live_index_for(&source);
                        if let Some(head) = this.live_list_hit_offset(
                            event.position,
                            &sel.block,
                            &editables,
                            Some(sel.anchor),
                            &source,
                            cx,
                        ) {
                            GlobalState::suppress_text_selection(cx);
                            this.live_press = None;
                            this.live_press_list_block = None;
                            this.set_live_list_selection(
                                Some(LiveListSelection {
                                    head,
                                    goal_x: None,
                                    ..sel
                                }),
                                cx,
                            );
                            cx.stop_propagation();
                            return;
                        }
                    } else {
                        // Shift+click into a different top-level block exits the
                        // active cross-item list selection cleanly.
                        this.cancel_pending_list_drag(cx);
                        this.live_list_dragging = false;
                        this.set_live_list_selection(None, cx);
                    }
                }
                if !inside {
                    this.live_editor
                        .update(cx, |editor, _| editor.clear_mouse_state());
                    this.live_press = Some(event.position);
                    // Option A: suppress TextView's read-only blue highlight on
                    // list blocks in Live Preview so dragging creates an
                    // editable cross-item selection directly.
                    if let Some(block) = list_block.clone() {
                        GlobalState::suppress_text_selection(cx);
                        this.preview
                            .update(cx, |preview, cx| preview.clear_selection(cx));
                        if event.modifiers.shift
                            && this.live_state.focus().as_ref() == Some(&block)
                        {
                            let (_, editables) = this.live_index_for(&source);
                            let anchor = this
                                .live_list_selection
                                .as_ref()
                                .filter(|sel| sel.block == block)
                                .map(|sel| sel.anchor)
                                .unwrap_or_else(|| this.live_editor.read(cx).anchor_offset());
                            if let Some(head) = this.live_list_hit_offset(
                                event.position,
                                &block,
                                &editables,
                                Some(anchor),
                                &source,
                                cx,
                            ) {
                                this.set_live_list_selection(
                                    Some(LiveListSelection {
                                        block,
                                        anchor,
                                        head,
                                        goal_x: None,
                                    }),
                                    cx,
                                );
                                this.live_press = None;
                                this.live_press_list_block = None;
                                cx.stop_propagation();
                                return;
                            }
                        }
                    }
                    this.live_press_list_block = list_block;
                } else {
                    this.live_press = None;
                    this.live_press_list_block = if table_active { None } else { list_block };
                }
            }))
            .capture_any_mouse_up(cx.listener(|this, event: &MouseUpEvent, window, cx| {
                if event.button != MouseButton::Left {
                    return;
                }
                if this.column_drag.is_some() {
                    this.live_press = None;
                    this.live_press_list_block = None;
                    return;
                }
                this.live_press_list_block = None;
                if this.live_list_dragging {
                    this.finish_list_drag(cx);
                    return;
                }
                if let Some(pending) = this.pending_list_drag.as_mut() {
                    pending.current = event.position;
                    pending.released = true;
                    this.live_press = None;
                    return;
                }
                live_log(format_args!(
                    "[live_up] pos={:?} press={:?}",
                    event.position, this.live_press
                ));
                this.live_editor
                    .update(cx, |editor, _| editor.end_selecting());
                let up_pos = event.position;
                // After the preview has placed its selection and noted any
                // link clicked (which stops the event short of a listener
                // here), but before the link is followed.
                let document = cx.entity().downgrade();
                window.defer(cx, move |window, cx| {
                    _ = document.update(cx, |this, cx| this.live_click(up_pos, window, cx));
                });
            }))
            .child(content)
            .when(
                self.live_press_list_block.is_some()
                    || self.live_list_dragging
                    || self.pending_list_drag.is_some(),
                |this| this.child(self.render_live_list_drag_tracker(cx)),
            )
    }

    /// Window-level move/up tracking for Option A cross-item list drag
    /// selection (starting either on a rendered list item or inside the active
    /// `LiveEditor`).
    fn render_live_list_drag_tracker(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let document = cx.weak_entity();
        canvas(
            |_, _, _| {},
            move |_, _, window, _| {
                let move_doc = document.clone();
                window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                    if !phase.capture() {
                        return;
                    }
                    let pressed_left = event.pressed_button == Some(MouseButton::Left);
                    let pos = event.position;
                    _ = move_doc.update(cx, |this, cx| {
                        if !pressed_left || preview_ext::is_scrollbar_clicked() {
                            this.finish_list_drag(cx);
                            this.cancel_pending_list_drag(cx);
                            return;
                        }
                        if this.live_list_dragging {
                            if let Some(mut sel) = this.live_list_selection.clone() {
                                let source = this.live_source_snapshot(cx);
                                let (_, editables) = this.live_index_for(&source);
                                this.auto_scroll_list_drag(pos.y, cx);
                                if let Some(head) = this.live_list_hit_offset(
                                    pos,
                                    &sel.block,
                                    &editables,
                                    Some(sel.anchor),
                                    &source,
                                    cx,
                                ) {
                                    sel.head = head;
                                    sel.goal_x = None;
                                    this.set_live_list_selection(Some(sel), cx);
                                }
                            }
                            return;
                        }
                        if let Some(pending) = this.pending_list_drag.as_mut() {
                            pending.current = pos;
                            return;
                        }
                        let Some(block) = this.live_press_list_block.clone() else {
                            return;
                        };
                        if let Some(press) = this.live_press {
                            let drag_px = (pos.x - press.x).abs().max((pos.y - press.y).abs());
                            if drag_px <= px(5.) {
                                return;
                            }
                            let source = this.live_source_snapshot(cx);
                            let (_, editables) = this.live_index_for(&source);
                            if this.live_state.focus().as_ref() == Some(&block)
                                && let Some(anchor) = this.live_list_hit_offset(
                                    press, &block, &editables, None, &source, cx,
                                )
                                && let Some(head) = this.live_list_hit_offset(
                                    pos,
                                    &block,
                                    &editables,
                                    Some(anchor),
                                    &source,
                                    cx,
                                )
                            {
                                this.live_press = None;
                                this.live_press_list_block = None;
                                this.live_list_dragging = true;
                                this.live_editor
                                    .update(cx, |editor, cx| editor.focus(window, cx));
                                this.set_live_list_selection(
                                    Some(LiveListSelection {
                                        block,
                                        anchor,
                                        head,
                                        goal_x: None,
                                    }),
                                    cx,
                                );
                                return;
                            }
                            let Some(first) = editables
                                .iter()
                                .find(|e| {
                                    block.start <= e.range.start
                                        && e.range.end <= block.end
                                        && !matches!(e.target, live::Target::Cell { .. })
                                })
                                .cloned()
                            else {
                                this.live_press_list_block = None;
                                return;
                            };
                            this.live_press = None;
                            this.live_press_list_block = None;
                            let caret = first.range.end;
                            this.live_open(&source, first, caret..caret, window, cx);
                            let generation = this.live_editor.read(cx).generation();
                            this.pending_list_drag = Some(PendingListDrag {
                                block,
                                generation,
                                press,
                                current: pos,
                                released: false,
                            });
                            this.live_editor.update(cx, |editor, cx| editor.conceal(cx));
                            this.resolve_pending_list_drag(20, window, cx);
                            return;
                        }
                        // Started inside the active `LiveEditor`: escalate into
                        // cross-item selection as soon as the pointer moves into
                        // a sibling item or past the editor's bounds.
                        if !this.live_editor.read(cx).is_selecting()
                            || this.live_state.focus().as_ref() != Some(&block)
                        {
                            return;
                        }
                        let Some(editable) = this.live_editable.clone() else {
                            return;
                        };
                        let outside = this.live_editor.read(cx).debug_bounds().is_some_and(|b| {
                            pos.y < b.top() - px(2.) || pos.y > b.bottom() + px(2.)
                        });
                        let source = this.live_source_snapshot(cx);
                        let (_, editables) = this.live_index_for(&source);
                        let anchor = this.live_editor.read(cx).anchor_offset();
                        let Some(head) = this.live_list_hit_offset(
                            pos,
                            &block,
                            &editables,
                            Some(anchor),
                            &source,
                            cx,
                        ) else {
                            return;
                        };
                        let hit_other = head < editable.range.start || head > editable.range.end;
                        if outside || hit_other {
                            this.live_press_list_block = None;
                            this.live_list_dragging = true;
                            this.live_editor
                                .update(cx, |editor, _| editor.end_selecting());
                            GlobalState::suppress_text_selection(cx);
                            this.set_live_list_selection(
                                Some(LiveListSelection {
                                    block,
                                    anchor,
                                    head,
                                    goal_x: None,
                                }),
                                cx,
                            );
                        }
                    });
                });
                let up_doc = document.clone();
                window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
                    if !phase.capture() || event.button != MouseButton::Left {
                        return;
                    }
                    let pos = event.position;
                    _ = up_doc.update(cx, |this, cx| {
                        this.live_press_list_block = None;
                        if this.live_list_dragging {
                            this.finish_list_drag(cx);
                        }
                        if let Some(pending) = this.pending_list_drag.as_mut() {
                            pending.current = pos;
                            pending.released = true;
                            this.live_press = None;
                        }
                    });
                });
            },
        )
        .absolute()
        .inset_0()
    }

    fn is_split(&self, cx: &App) -> bool {
        let settings = AppSettings::get(cx);
        settings.layout == Layout::Split && !settings.focus_mode
    }

    fn column_width_rems(&self, cx: &App) -> f32 {
        self.column_drag.as_ref().map_or_else(
            || AppSettings::get(cx).readable_width_rems,
            |drag| drag.current_rems,
        )
    }

    /// Slim drag handles along both outer edges of the centered text column.
    /// Uses `block_mouse_except_scroll` so margin wheel scrolling still reaches
    /// the pane below, and double-clicking resets to the default width.
    fn render_column_handles(
        &self,
        scope: &'static str,
        pane_width: Pixels,
        inset: Pixels,
        measured: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let rem = cx.theme().font_size;
        let visible = measured && pane_width > rem * (MIN_COLUMN_WIDTH_REMS + 4.);
        let dragging = self.column_drag.is_some();
        let accent = cx.theme().primary;
        let handle = |side_ix: usize, side: f32| {
            let line_opacity = if dragging { 0.65 } else { 0. };
            div()
                .id((scope, side_ix))
                .absolute()
                .top_0()
                .bottom_0()
                .w(px(10.))
                .map(|this| {
                    let offset = (inset - px(5.)).max(px(0.));
                    if side < 0. {
                        this.left(offset)
                    } else {
                        this.right(offset)
                    }
                })
                .flex()
                .items_center()
                .justify_center()
                .cursor_col_resize()
                .block_mouse_except_scroll()
                .child(div().w(px(2.)).h_full().bg(accent.opacity(line_opacity)))
                .when(!dragging, |this| {
                    this.hover(move |style| style.bg(accent.opacity(0.18)))
                })
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                        this.live_press = None;
                        GlobalState::suppress_text_selection(cx);
                        if event.click_count >= 2 {
                            this.column_drag = None;
                            AppSettings::update(cx, |settings| {
                                settings.readable_width_rems = DEFAULT_COLUMN_WIDTH_REMS;
                            });
                            cx.stop_propagation();
                            cx.notify();
                            return;
                        }
                        let rem = cx.theme().font_size;
                        let start_width_px = (pane_width - inset * 2.).max(px(0.));
                        let current_rems = if rem > px(0.) {
                            clamp_column_width_rems(f32::from(start_width_px) / f32::from(rem))
                        } else {
                            DEFAULT_COLUMN_WIDTH_REMS
                        };
                        this.column_drag = Some(ColumnDrag {
                            side,
                            start_x: event.position.x,
                            start_width_px,
                            pane_width,
                            current_rems,
                        });
                        cx.stop_propagation();
                        cx.notify();
                    }),
                )
        };
        div().absolute().inset_0().when(visible, |this| {
            this.child(handle(0, -1.)).child(handle(1, 1.))
        })
    }

    /// Window-level move/up tracking for an active text-column resize drag.
    fn render_column_drag_tracker(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let document = cx.weak_entity();
        canvas(
            |_, _, _| {},
            move |_, _, window, _| {
                let move_doc = document.clone();
                window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
                    if !phase.capture() {
                        return;
                    }
                    let pressed_left = event.pressed_button == Some(MouseButton::Left);
                    let pos_x = event.position.x;
                    _ = move_doc.update(cx, |this, cx| {
                        let Some(drag) = this.column_drag.as_mut() else {
                            return;
                        };
                        if !pressed_left {
                            let rems = drag.current_rems;
                            this.column_drag = None;
                            AppSettings::update(cx, |settings| {
                                settings.readable_width_rems = rems;
                            });
                            cx.notify();
                            return;
                        }
                        let rem = cx.theme().font_size;
                        let next_rems = compute_dragged_column_rems(drag, pos_x, rem);
                        if (drag.current_rems - next_rems).abs() >= 0.05 {
                            drag.current_rems = next_rems;
                            cx.notify();
                        }
                    });
                });
                let up_doc = document.clone();
                window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
                    if !phase.capture() || event.button != MouseButton::Left {
                        return;
                    }
                    _ = up_doc.update(cx, |this, cx| {
                        if let Some(drag) = this.column_drag.take() {
                            this.live_press = None;
                            AppSettings::update(cx, |settings| {
                                settings.readable_width_rems = drag.current_rems;
                            });
                            cx.notify();
                        }
                    });
                });
            },
        )
        .absolute()
        .inset_0()
    }

    fn start_auto_scroll(
        &mut self,
        origin: Point<Pixels>,
        target: ScrollDriver,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_scroll_driver(target);
        let executor = cx.background_executor().clone();
        let task = cx.spawn_in(window, async move |this, cx| {
            loop {
                executor.timer(Duration::from_millis(16)).await;
                let keep_going = this
                    .update(cx, |this, cx| {
                        if this.auto_scroll.is_none() {
                            return false;
                        }
                        this.tick_auto_scroll(cx);
                        this.auto_scroll.is_some()
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        });
        self.auto_scroll = Some(AutoScroll {
            origin,
            cursor: origin,
            target,
            last_tick: Instant::now(),
            _task: task,
        });
        cx.notify();
    }

    fn stop_auto_scroll(&mut self, cx: &mut Context<Self>) {
        if self.auto_scroll.take().is_some() {
            cx.notify();
        }
    }

    fn tick_auto_scroll(&mut self, cx: &mut Context<Self>) {
        let now = Instant::now();
        let (target, step) = {
            let Some(state) = self.auto_scroll.as_mut() else {
                return;
            };
            let dt = now
                .saturating_duration_since(state.last_tick)
                .as_secs_f32()
                .clamp(0.0, 0.05);
            state.last_tick = now;
            let dy = f32::from(state.cursor.y - state.origin.y);
            (state.target, auto_scroll_velocity(dy) * dt)
        };
        if step.abs() < 0.05 {
            return;
        }
        match target {
            ScrollDriver::Editor => {
                self.editor.update(cx, |editor, cx| {
                    let offset = editor.scroll_offset();
                    let next_y = (offset.y - px(step)).min(px(0.));
                    editor.set_scroll_offset(point(offset.x, next_y), cx);
                });
            }
            ScrollDriver::Preview => {
                let list = self.preview.read(cx).list_state().clone();
                list.scroll_by(px(step));
                self.preview.update(cx, |_, cx| cx.notify());
            }
        }
    }

    /// Anchor badge and vertical-resize cursor hint shown during auto-scroll.
    fn render_auto_scroll_overlay(&self, origin: Point<Pixels>, cx: &App) -> impl IntoElement {
        let local = point(
            origin.x - self.container_origin.x,
            origin.y - self.container_origin.y,
        );
        let fg = cx.theme().foreground;
        div().absolute().inset_0().cursor_ns_resize().child(
            div()
                .absolute()
                .left(local.x - px(13.))
                .top(local.y - px(13.))
                .w(px(26.))
                .h(px(26.))
                .rounded_full()
                .border_1()
                .border_color(cx.theme().border)
                .bg(cx.theme().background.opacity(0.92))
                .shadow_md()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .child(Icon::new(IconName::ChevronUp).size(px(9.)).text_color(fg))
                .child(div().w(px(3.)).h(px(3.)).rounded_full().bg(fg))
                .child(Icon::new(IconName::ChevronDown).size(px(9.)).text_color(fg)),
        )
    }

    /// Window-level pointer tracking and outside-click dismissal for auto-scroll.
    fn render_auto_scroll_tracker(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let document = cx.weak_entity();
        canvas(
            |_, _, _| {},
            move |_, _, window, _| {
                let move_doc = document.clone();
                window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
                    if !phase.capture() {
                        return;
                    }
                    let pos = event.position;
                    _ = move_doc.update(cx, |this, _| {
                        if let Some(state) = this.auto_scroll.as_mut() {
                            state.cursor = pos;
                        }
                    });
                });
                let down_doc = document.clone();
                window.on_mouse_event(move |_: &MouseDownEvent, phase, _, cx| {
                    if !phase.capture() {
                        return;
                    }
                    _ = down_doc.update(cx, |this, cx| {
                        this.stop_auto_scroll(cx);
                    });
                });
            },
        )
        .absolute()
        .inset_0()
    }

    /// A pane fills the view unless the editor and preview share it, in
    /// which case its last measured width is used.
    fn pane_width(&self, measured: Pixels, window: &Window, cx: &App) -> Pixels {
        let settings = AppSettings::get(cx);
        match settings.layout {
            Layout::Split if !settings.focus_mode => measured,
            _ if measured > px(0.) => measured,
            _ => window.viewport_size().width,
        }
    }
}

impl Render for DocumentView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Shown in Live Preview (newly opened, or the layout just chosen):
        // open the block at the caret.
        if !self.hibernated
            && !self.is_large_protected()
            && Self::is_live(cx)
            && self.live_editable.is_none()
        {
            let document = cx.entity();
            window.defer(cx, move |window, cx| {
                document.update(cx, |this, cx| {
                    if !this.hibernated
                        && !this.is_large_protected()
                        && Self::is_live(cx)
                        && this.live_editable.is_none()
                    {
                        let caret = this.editor.read(cx).cursor();
                        this.live_open_at(caret, window, cx);
                    }
                });
            });
        }
        if self.analysis_task.is_none()
            && let Some(anchor) = self.pending_anchor.take()
        {
            let document = cx.entity();
            window.defer(cx, move |window, cx| {
                document.update(cx, |this, cx| this.reveal_anchor(&anchor, window, cx));
            });
        }
        let settings = AppSettings::get(cx);
        let layout = if settings.focus_mode {
            Layout::Editor
        } else {
            settings.layout
        };
        let body = if self.is_large_protected() {
            v_flex()
                .size_full()
                .child(self.render_large_doc_banner(cx))
                .child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .child(self.render_editor(window, cx)),
                )
                .into_any_element()
        } else {
            match layout {
                Layout::Editor => self.render_editor(window, cx).into_any_element(),
                Layout::Preview => self.render_preview(window, cx).into_any_element(),
                Layout::Live => self.render_live(window, cx).into_any_element(),
                Layout::Split => h_resizable("document-split")
                    .child(
                        resizable_panel()
                            .size_range(rems(16.).to_pixels(window.rem_size())..Pixels::MAX)
                            .child(self.render_editor(window, cx)),
                    )
                    .child(
                        resizable_panel()
                            .size_range(rems(16.).to_pixels(window.rem_size())..Pixels::MAX)
                            .child(self.render_preview(window, cx)),
                    )
                    .into_any_element(),
            }
        };
        let document = cx.weak_entity();
        div()
            .relative()
            .size_full()
            .capture_any_mouse_down(cx.listener(|this, _: &MouseDownEvent, _, cx| {
                if this.auto_scroll.is_some() {
                    this.stop_auto_scroll(cx);
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &Escape, _, cx| {
                if this.auto_scroll.is_some() {
                    this.stop_auto_scroll(cx);
                    cx.stop_propagation();
                }
            }))
            .child(body)
            .when_some(
                self.preview_find.as_ref().filter(|find| {
                    find.open && !Self::shows_editor(cx) && !self.is_large_protected()
                }),
                |this, find| this.child(find.render(cx)),
            )
            .when(self.column_drag.is_some(), |this| {
                this.child(self.render_column_drag_tracker(cx))
            })
            .when_some(self.auto_scroll.as_ref(), |this, state| {
                this.child(self.render_auto_scroll_overlay(state.origin, cx))
                    .child(self.render_auto_scroll_tracker(cx))
            })
            .on_prepaint(move |bounds, _, cx| {
                let origin = bounds.origin;
                cx.defer(move |cx| {
                    _ = document.update(cx, |this, cx| {
                        let moved = (this.container_origin.x - origin.x).abs() >= px(0.5)
                            || (this.container_origin.y - origin.y).abs() >= px(0.5);
                        if moved {
                            this.container_origin = origin;
                            if this.auto_scroll.is_some() {
                                cx.notify();
                            }
                        }
                    });
                });
            })
            .into_any_element()
    }
}

/// An image to add to the document.
enum ImageSource {
    /// Pasted image data, with its file extension.
    Bytes(Vec<u8>, &'static str),
    File(PathBuf),
}

fn is_image_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" | "bmp"
            )
        })
}

/// Put `image` where the document can link it, returning the link path
/// (relative to `dir`) and alt text. Files already inside `dir` stay put.
fn store_image(
    image: &ImageSource,
    dir: &Path,
    folder: &str,
    stem: &str,
) -> std::io::Result<(String, String)> {
    if let ImageSource::File(path) = image
        && let Ok(relative) = path.strip_prefix(dir)
    {
        let alt = path
            .file_stem()
            .map(|stem| stem.to_string_lossy().to_string())
            .unwrap_or_default();
        return Ok((link_path(relative), alt));
    }
    let target_dir = dir.join(folder);
    std::fs::create_dir_all(&target_dir)?;
    let (name, extension) = match image {
        ImageSource::Bytes(_, extension) => {
            let now = chrono_like_timestamp();
            (format!("{stem}-{now}"), extension.to_string())
        }
        ImageSource::File(path) => (
            path.file_stem()
                .map(|stem| stem.to_string_lossy().to_string())
                .unwrap_or_else(|| "image".to_string()),
            path.extension()
                .map(|ext| ext.to_string_lossy().to_lowercase())
                .unwrap_or_else(|| "png".to_string()),
        ),
    };
    let name: String = name
        .chars()
        .map(|ch| {
            if ch.is_whitespace() || "/\\:*?\"<>|".contains(ch) {
                '-'
            } else {
                ch
            }
        })
        .collect();
    // Never overwrite: number the name until it is free.
    let mut target = target_dir.join(format!("{name}.{extension}"));
    let mut counter = 2;
    while target.exists() {
        target = target_dir.join(format!("{name}-{counter}.{extension}"));
        counter += 1;
    }
    match image {
        ImageSource::Bytes(bytes, _) => std::fs::write(&target, bytes)?,
        ImageSource::File(path) => {
            std::fs::copy(path, &target)?;
        }
    }
    let relative = link_path(target.strip_prefix(dir).unwrap_or(&target));
    // Pasted images have no name worth describing them by.
    let alt = match image {
        ImageSource::Bytes(..) => "image".to_string(),
        ImageSource::File(_) => name,
    };
    Ok((relative, alt))
}

/// `path` as a Markdown link, which separates folders with `/` on every
/// system (Windows paths use `\\`).
fn link_path(path: &Path) -> String {
    path.components()
        .map(|component| component.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// `YYYYMMDD-HHMMSS` in UTC, for naming pasted images.
fn chrono_like_timestamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    let (days, rest) = (secs / 86_400, secs % 86_400);
    // Civil date from days since 1970 (Howard Hinnant's algorithm).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}{month:02}{day:02}-{:02}{:02}{:02}",
        rest / 3_600,
        rest % 3_600 / 60,
        rest % 60
    )
}

/// The paragraph (run of non-blank lines) around `offset`.
fn paragraph_at(text: &str, offset: usize) -> Range<usize> {
    let offset = floor_char_boundary(text, offset);
    let mut start = text[..offset].rfind('\n').map_or(0, |ix| ix + 1);
    while start > 0 {
        let previous = text[..start - 1].rfind('\n').map_or(0, |ix| ix + 1);
        if text[previous..start - 1].trim().is_empty() {
            break;
        }
        start = previous;
    }
    let mut end = text[offset..]
        .find('\n')
        .map_or(text.len(), |ix| offset + ix);
    while end < text.len() {
        let next_end = text[end + 1..]
            .find('\n')
            .map_or(text.len(), |ix| end + 1 + ix);
        if text[end + 1..next_end].trim().is_empty() {
            break;
        }
        end = next_end;
    }
    start..end
}

fn floor_char_boundary(text: &str, offset: usize) -> usize {
    let mut offset = offset.min(text.len());
    while !text.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

/// Horizontal inset that keeps text within a readable column, centered in a
/// pane of `width`, but never tighter than the standard pane padding.
fn column_inset(width: Pixels, width_rems: f32, cx: &App) -> Pixels {
    let rem = cx.theme().font_size;
    let min = rem * 1.5;
    let column = rem * width_rems;
    ((width - column) / 2.).max(min)
}

fn compute_dragged_column_rems(drag: &ColumnDrag, pointer_x: Pixels, rem: Pixels) -> f32 {
    if rem <= px(0.) {
        return DEFAULT_COLUMN_WIDTH_REMS;
    }
    let max_w = (drag.pane_width - rem * 3.).max(px(0.));
    let min_w = (rem * MIN_COLUMN_WIDTH_REMS).min(max_w);
    let next_w =
        (drag.start_width_px + (pointer_x - drag.start_x) * (2. * drag.side)).clamp(min_w, max_w);
    clamp_column_width_rems(f32::from(next_w) / f32::from(rem))
}

/// Write Live Preview click diagnostics when `MALGEL_DEBUG_LIVE` is set.
/// Writes to the path given in the env var, or `%TEMP%/malgel-live-debug.log`
/// when set to `1`/`true`, so logs survive Windows `windows_subsystem`.
fn live_log(args: std::fmt::Arguments<'_>) {
    use std::{io::Write as _, path::PathBuf, sync::OnceLock};
    static LOG_PATH: OnceLock<Option<PathBuf>> = OnceLock::new();
    let Some(path) = LOG_PATH.get_or_init(|| {
        let value = std::env::var_os("MALGEL_DEBUG_LIVE")?;
        if value.is_empty() || value == "0" {
            return None;
        }
        if value == "1" || value.eq_ignore_ascii_case("true") {
            Some(std::env::temp_dir().join("malgel-live-debug.log"))
        } else {
            Some(PathBuf::from(value))
        }
    }) else {
        return;
    };
    let line = format!("{args}\n");
    eprint!("{line}");
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = file.write_all(line.as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_paragraph_around_the_caret() {
        let text = "one\n\ntwo\nlines\n\nthree";
        assert_eq!(&text[paragraph_at(text, 6)], "two\nlines");
        assert_eq!(&text[paragraph_at(text, 0)], "one");
        assert_eq!(&text[paragraph_at(text, text.len())], "three");
    }

    #[test]
    fn links_use_forward_slashes() {
        let path = Path::new("assets").join("shots").join("a b.png");
        assert_eq!(link_path(&path), "assets/shots/a b.png");
    }

    #[test]
    fn auto_scroll_velocity_deadzone_symmetry_and_cap() {
        assert_eq!(auto_scroll_velocity(0.0), 0.0);
        assert_eq!(auto_scroll_velocity(9.9), 0.0);
        assert_eq!(auto_scroll_velocity(-9.9), 0.0);

        let v20 = auto_scroll_velocity(20.0);
        let v100 = auto_scroll_velocity(100.0);
        let v500 = auto_scroll_velocity(500.0);

        assert!((v20 - 46.0).abs() < 1e-4);
        assert!((v100 - 846.0).abs() < 1e-4);
        assert_eq!(v500, 3000.0);

        assert_eq!(auto_scroll_velocity(-20.0), -v20);
        assert_eq!(auto_scroll_velocity(-100.0), -v100);
        assert_eq!(auto_scroll_velocity(-500.0), -v500);

        assert!(0.0 < v20 && v20 < v100 && v100 < v500);
        assert!(v500 <= 3000.0);
        assert!(auto_scroll_velocity(-500.0).abs() <= 3000.0);
    }

    #[test]
    fn column_drag_is_symmetric_and_starts_from_visible_width() {
        let rem = px(16.);
        // Wide pane: dragging right edge outward by 40px widens by 80px (+5rem).
        let right = ColumnDrag {
            side: 1.,
            start_x: px(1000.),
            start_width_px: px(736.),
            pane_width: px(1400.),
            current_rems: 46.,
        };
        assert_eq!(compute_dragged_column_rems(&right, px(1040.), rem), 51.);
        // Left edge outward by 40px produces the exact same widening.
        let left = ColumnDrag { side: -1., ..right };
        assert_eq!(compute_dragged_column_rems(&left, px(960.), rem), 51.);
        // Narrow pane: starting from clamped visible width shrinks immediately.
        let narrow = ColumnDrag {
            side: 1.,
            start_x: px(476.),
            start_width_px: px(452.),
            pane_width: px(500.),
            current_rems: 28.25,
        };
        assert_eq!(compute_dragged_column_rems(&narrow, px(466.), rem), 27.);
        // Never shrinks below 20rem or exceeds pane minus 3rem margins.
        assert_eq!(
            compute_dragged_column_rems(&narrow, px(0.), rem),
            MIN_COLUMN_WIDTH_REMS
        );
        assert_eq!(compute_dragged_column_rems(&narrow, px(900.), rem), 28.25);
    }

    #[test]
    fn stores_images_without_overwriting() {
        let dir = std::env::temp_dir().join(format!("malgel-images-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let bytes = ImageSource::Bytes(vec![1, 2, 3], "png");
        let (first, _) = store_image(&bytes, &dir, "assets", "My notes").unwrap();
        assert!(
            first.starts_with("assets/My-notes-") && first.ends_with(".png"),
            "{first}"
        );
        let outside = std::env::temp_dir().join(format!("malgel-pic-{}.png", std::process::id()));
        std::fs::write(&outside, [0]).unwrap();
        let (copied, alt) =
            store_image(&ImageSource::File(outside.clone()), &dir, "assets", "x").unwrap();
        assert!(copied.starts_with("assets/malgel-pic-"));
        assert!(alt.starts_with("malgel-pic-"));
        let (again, _) =
            store_image(&ImageSource::File(outside.clone()), &dir, "assets", "x").unwrap();
        assert_ne!(copied, again);
        // A file already next to the document is linked in place.
        let (linked, _) =
            store_image(&ImageSource::File(dir.join(&copied)), &dir, "assets", "x").unwrap();
        assert_eq!(linked, copied);
        let _ = std::fs::remove_file(outside);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn formats_timestamps() {
        let stamp = chrono_like_timestamp();
        assert_eq!(stamp.len(), 15);
        assert!(stamp.starts_with("20"));
    }

    #[test]
    fn live_undo_step_coalescing_and_replay() {
        let apply_replay = |doc: &mut String, step: &LiveUndoStep, redo: bool| -> usize {
            let (range, expected, replacement, at) = step.replay(redo);
            assert_eq!(doc.get(range.clone()), Some(expected));
            doc.replace_range(range, replacement);
            at
        };

        // Forward typing burst coalesces cleanly, then backspaces part of it.
        let mut step = LiveUndoStep {
            range: 2..2,
            removed: String::new(),
            inserted: "a".to_string(),
            caret_before: 2,
            caret_after: 3,
        };
        assert!(step.try_coalesce(&LiveUndoStep {
            range: 3..3,
            removed: String::new(),
            inserted: "😀".to_string(),
            caret_before: 3,
            caret_after: 7,
        }));
        assert!(step.try_coalesce(&LiveUndoStep {
            range: 3..7,
            removed: "😀".to_string(),
            inserted: String::new(),
            caret_before: 3,
            caret_after: 3,
        }));
        assert!(step.try_coalesce(&LiveUndoStep {
            range: 3..3,
            removed: String::new(),
            inserted: "b".to_string(),
            caret_before: 3,
            caret_after: 4,
        }));
        assert_eq!(step.inserted, "ab");
        assert_eq!(step.caret_before, 2);
        assert_eq!(step.caret_after, 4);

        let mut doc = "hiab!".to_string();
        assert_eq!(apply_replay(&mut doc, &step, false), 2);
        assert_eq!(doc, "hi!");
        assert_eq!(apply_replay(&mut doc, &step, true), 4);
        assert_eq!(doc, "hiab!");

        // Non-adjacent edit must NOT coalesce.
        assert!(!step.try_coalesce(&LiveUndoStep {
            range: 0..0,
            removed: String::new(),
            inserted: "x".to_string(),
            caret_before: 0,
            caret_after: 1,
        }));

        // Consecutive backspaces deleting original text backwards coalesce.
        let mut bs = LiveUndoStep {
            range: 4..5,
            removed: "o".to_string(),
            inserted: String::new(),
            caret_before: 4,
            caret_after: 4,
        };
        assert!(bs.try_coalesce(&LiveUndoStep {
            range: 3..4,
            removed: "l".to_string(),
            inserted: String::new(),
            caret_before: 3,
            caret_after: 3,
        }));
        assert_eq!(bs.range, 3..5);
        assert_eq!(bs.removed, "lo");
        let mut doc = "hel".to_string();
        assert_eq!(apply_replay(&mut doc, &bs, false), 3);
        assert_eq!(doc, "hello");
        assert_eq!(apply_replay(&mut doc, &bs, true), 3);
        assert_eq!(doc, "hel");

        // Consecutive forward deletes coalesce.
        let mut del = LiveUndoStep {
            range: 1..2,
            removed: "e".to_string(),
            inserted: String::new(),
            caret_before: 1,
            caret_after: 1,
        };
        assert!(del.try_coalesce(&LiveUndoStep {
            range: 1..2,
            removed: "l".to_string(),
            inserted: String::new(),
            caret_before: 1,
            caret_after: 1,
        }));
        assert_eq!(del.range, 1..3);
        assert_eq!(del.removed, "el");
        let mut doc = "hlo".to_string();
        assert_eq!(apply_replay(&mut doc, &del, false), 1);
        assert_eq!(doc, "hello");
        assert_eq!(apply_replay(&mut doc, &del, true), 1);
        assert_eq!(doc, "hlo");
    }

    #[gpui_kit::test]
    fn live_preview_delta_undo_redo_and_coalescing(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::VisualTestContext;

        let initial = "Hello world\n\nSecond paragraph.\n";
        let (doc, cx) = {
            cx.update(|cx| {
                gpui_kit::init(cx);
                crate::themes::init(
                    crate::settings::Settings {
                        layout: Layout::Live,
                        ..crate::settings::Settings::default()
                    },
                    cx,
                );
            });
            cx.add_window_view(|window, cx| {
                DocumentView::new(initial.to_string(), None, LineEnding::Lf, window, cx)
            })
        };
        let cx: &mut VisualTestContext = cx;
        let settle = |cx: &mut VisualTestContext| {
            for _ in 0..4 {
                cx.run_until_parked();
                cx.update(|window, cx| {
                    window.draw(cx).clear(cx);
                    window.simulate_next_frame(cx);
                });
            }
        };
        settle(cx);

        cx.update(|window, cx| {
            doc.update(cx, |d, cx| {
                d.live_open_at(5, window, cx);
                // Simulate a coalesced single-char typing burst with emoji.
                for (offset, ch) in [(5, "!"), (6, "😀"), (10, "?")] {
                    d.live_editor.update(cx, |ed, cx| {
                        let local = ed.value().to_string();
                        let next = format!("{}{}{}", &local[..offset], ch, &local[offset..]);
                        let generation = ed.generation();
                        ed.set_value(
                            next,
                            0,
                            crate::live_inline::Mode::Prose,
                            crate::live_editor::Frame::Text,
                            String::new(),
                            generation,
                            cx,
                        );
                        let caret = offset + ch.len();
                        ed.set_selected_range(caret..caret, cx);
                    });
                    d.live_changed(window, cx);
                }
                assert_eq!(
                    d.editor.read(cx).value(),
                    "Hello!😀? world\n\nSecond paragraph.\n"
                );
                assert_eq!(d.live_undo.len(), 1, "burst should coalesce into 1 step");
                assert!(d.live_redo.is_empty());

                // Non-typing edit via `apply` creates a second step.
                d.apply(
                    Edit {
                        range: 0..5,
                        text: "Greetings".to_string(),
                        selection: 9..9,
                    },
                    window,
                    cx,
                );
                assert_eq!(
                    d.editor.read(cx).value(),
                    "Greetings!😀? world\n\nSecond paragraph.\n"
                );
                assert_eq!(d.live_undo.len(), 2);

                // Undo `apply` edit.
                assert!(d.live_history(false, window, cx));
                assert_eq!(
                    d.editor.read(cx).value(),
                    "Hello!😀? world\n\nSecond paragraph.\n"
                );
                assert_eq!(d.live_undo.len(), 1);
                assert_eq!(d.live_redo.len(), 1);

                // Undo coalesced typing burst.
                assert!(d.live_history(false, window, cx));
                assert_eq!(d.editor.read(cx).value(), initial);
                assert!(d.live_undo.is_empty());
                assert_eq!(d.live_redo.len(), 2);

                // Redo both steps.
                assert!(d.live_history(true, window, cx));
                assert_eq!(
                    d.editor.read(cx).value(),
                    "Hello!😀? world\n\nSecond paragraph.\n"
                );
                assert!(d.live_history(true, window, cx));
                assert_eq!(
                    d.editor.read(cx).value(),
                    "Greetings!😀? world\n\nSecond paragraph.\n"
                );
                assert_eq!(d.live_undo.len(), 2);
                assert!(d.live_redo.is_empty());

                // Verify LIVE_UNDO_LIMIT is respected.
                for i in 0..(LIVE_UNDO_LIMIT + 10) {
                    d.live_push_undo(LiveUndoStep {
                        range: 0..0,
                        removed: String::new(),
                        inserted: format!("{i}"),
                        caret_before: 0,
                        caret_after: 1,
                    });
                }
                assert_eq!(d.live_undo.len(), LIVE_UNDO_LIMIT);

                // Closing Live Preview drops the cached index and undo/redo stacks.
                assert!(d.live_index.is_some());
                d.live_close(window, cx);
                assert!(d.live_index.is_none());
                assert!(d.live_undo.is_empty());
                assert!(d.live_redo.is_empty());
            });
        });
    }

    #[gpui_kit::test]
    fn live_preview_exits_table_on_outside_click(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::VisualTestContext;

        let md = concat!(
            "# Top Heading\n\n",
            "Above paragraph.\n\n",
            "| Col A | Col B |\n",
            "| --- | --- |\n",
            "| $x^2$ | value |\n",
            "| $\\alpha$ | other |\n\n",
            "Below paragraph.\n",
        );

        let (doc, cx) = {
            cx.update(|cx| {
                gpui_kit::init(cx);
                crate::themes::init(
                    crate::settings::Settings {
                        layout: Layout::Live,
                        ..crate::settings::Settings::default()
                    },
                    cx,
                );
            });
            cx.add_window_view(|window, cx| {
                DocumentView::new(md.to_string(), None, LineEnding::Lf, window, cx)
            })
        };
        let cx: &mut VisualTestContext = cx;
        for _ in 0..8 {
            cx.run_until_parked();
            cx.update(|window, cx| {
                window.draw(cx).clear(cx);
            });
        }

        let item_center = |ix: usize, cx: &mut VisualTestContext| {
            doc.read_with(cx, |d, cx| {
                let list = d.preview.read(cx).list_state();
                let b = list.bounds_for_item(ix);
                b.map(|b| b.center())
            })
        };
        let dump = |label: &str, cx: &mut VisualTestContext| {
            doc.read_with(cx, |d, cx| {
                let ed = d.live_editor.read(cx);
                let list = d.preview.read(cx).list_state();
                let blocks = live::blocks(&d.editor.read(cx).value());
                eprintln!(
                    "[{label}] editable={:?} origin={} text_bounds={:?} cell_sel={} sel={:?} list_count={} blocks_len={} b0={:?} b1={:?} b2={:?} b3={:?}",
                    d.live_editable.as_ref().map(|e| (&e.target, &e.range)),
                    ed.origin(),
                    ed.text_bounds(),
                    ed.has_cell_selection(),
                    d.preview.read(cx).selected_source_range(),
                    list.item_count(),
                    blocks.len(),
                    list.bounds_for_item(0),
                    list.bounds_for_item(1),
                    list.bounds_for_item(2),
                    list.bounds_for_item(3),
                );
            });
        };

        let click = |pos: Point<Pixels>, cx: &mut VisualTestContext| {
            cx.simulate_mouse_down(pos, MouseButton::Left, Default::default());
            cx.simulate_mouse_up(pos, MouseButton::Left, Default::default());
            for _ in 0..6 {
                cx.run_until_parked();
                cx.update(|window, cx| {
                    window.draw(cx).clear(cx);
                });
            }
        };

        dump("initial", cx);
        let p_table = item_center(2, cx).expect("table row bounds");
        let p_below = item_center(3, cx).expect("below row bounds");
        let p_above = item_center(1, cx).expect("above row bounds");
        let p_head = item_center(0, cx).expect("heading row bounds");

        // 1) Click into the table.
        click(p_table, cx);
        dump("after click table", cx);

        // 2) Click a second spot inside the table (to mimic selecting another cell).
        let p_table_2 = point(p_table.x + px(80.), p_table.y + px(24.));
        click(p_table_2, cx);
        dump("after click table 2", cx);

        // 3) Now click outside the table: below paragraph!
        click(p_below, cx);
        dump("after click below", cx);
        let below_target = doc.read_with(cx, |d, _| {
            d.live_editable.as_ref().map(|e| e.target.clone())
        });
        assert_eq!(
            below_target,
            Some(live::Target::Paragraph),
            "click below table failed"
        );

        // 4) Click back into table, then click heading above!
        click(p_table, cx);
        dump("after re-enter table", cx);
        click(p_head, cx);
        dump("after click heading", cx);
        let head_target = doc.read_with(cx, |d, _| {
            d.live_editable.as_ref().map(|e| e.target.clone())
        });
        assert!(
            matches!(head_target, Some(live::Target::Heading(1))),
            "click above table failed"
        );

        // 5) Click into table, drag slightly (3px) inside table, then click above paragraph!
        click(p_table, cx);
        cx.simulate_mouse_down(p_table, MouseButton::Left, Default::default());
        cx.simulate_mouse_move(
            point(p_table.x + px(3.), p_table.y + px(2.)),
            Some(MouseButton::Left),
            Default::default(),
        );
        cx.simulate_mouse_up(
            point(p_table.x + px(3.), p_table.y + px(2.)),
            MouseButton::Left,
            Default::default(),
        );
        for _ in 0..6 {
            cx.run_until_parked();
            cx.update(|window, cx| {
                window.draw(cx).clear(cx);
            });
        }
        dump("after slight drag in table", cx);
        click(p_above, cx);
        dump("after click above", cx);
        let above_target = doc.read_with(cx, |d, _| {
            d.live_editable.as_ref().map(|e| e.target.clone())
        });
        assert_eq!(
            above_target,
            Some(live::Target::Paragraph),
            "click above paragraph failed"
        );
    }

    #[gpui_kit::test]
    fn live_preview_exits_complex_table_in_all_scenarios(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::VisualTestContext;

        let md = concat!(
            "# 标题\n\n",
            "前一段文本。\n\n",
            "- **守法付费用户**：$$B_p = \\tau + GC(Y, f) \\tag{3}$$\n",
            "- **逃票用户**（期望罚款 $\\pi \\cdot h$ 与成本 $EC$）\n\n",
            "| 参数组 | 符号 | 含义 | 数值与说明 |\n",
            "| --- | --- | --- | --- |\n",
            "| **超弹性** | $\\xi_p, \\xi_e$ | 买票需求与逃票需求的**需求超弹性**（Boiteux 1956） | 含直接与交叉弹性 |\n",
            "| **模拟参数** | $\\theta^p, \\theta^e, \\eta$ | NL 买票/逃票固有偏好常数与巢参数（越小替代越强） | $\\theta^p=0.34, \\theta^e=0.03, \\eta=0.87$ |\n",
            "| | $\\beta_0, \\beta_1, \\beta_2$ | 逃票成本对单站上车人数 $b$ 和满载率 $\\phi$ 的常数弹性 | $\\beta_0=10.59, \\beta_1=-1.65, \\beta_2=-0.17$ |\n",
            "| | $T, t, L, s, l$ | 纯行驶周转时间、人均上下车时间、线路全长、站距、平均乘距 | 2.72 h, 5 s, 60 km, 0.5 km, 10 km |\n\n",
            "表格后面的普通文本段落。\n\n",
            "## 另一个标题\n\n",
            "另一个段落文本，包含公式 $a + b$。\n",
        );

        let (doc, cx) = {
            cx.update(|cx| {
                gpui_kit::init(cx);
                crate::themes::init(
                    crate::settings::Settings {
                        layout: Layout::Live,
                        ..crate::settings::Settings::default()
                    },
                    cx,
                );
            });
            cx.add_window_view(|window, cx| {
                DocumentView::new(md.to_string(), None, LineEnding::Lf, window, cx)
            })
        };
        let cx: &mut VisualTestContext = cx;
        let settle = |cx: &mut VisualTestContext| {
            for _ in 0..8 {
                cx.run_until_parked();
                cx.update(|window, cx| {
                    window.draw(cx).clear(cx);
                    window.simulate_next_frame(cx);
                });
            }
        };
        settle(cx);

        let dump = |label: &str, cx: &mut VisualTestContext| {
            doc.read_with(cx, |d, cx| {
                let ed = d.live_editor.read(cx);
                let list = d.preview.read(cx).list_state();
                let blocks = live::blocks(&d.editor.read(cx).value());
                eprintln!(
                    "[{label}] editable={:?} origin={} gen={} bounds={:?} cell_sel={} sel={:?} list={} blocks={} b3={:?} b4={:?} b5={:?}",
                    d.live_editable.as_ref().map(|e| (&e.target, &e.range)),
                    ed.origin(),
                    ed.generation(),
                    ed.debug_bounds(),
                    ed.has_cell_selection(),
                    d.preview.read(cx).selected_source_range(),
                    list.item_count(),
                    blocks.len(),
                    list.bounds_for_item(3),
                    list.bounds_for_item(4),
                    list.bounds_for_item(5),
                );
            });
        };
        let click = |pos: Point<Pixels>, cx: &mut VisualTestContext| {
            cx.simulate_mouse_down(pos, MouseButton::Left, Default::default());
            cx.simulate_mouse_up(pos, MouseButton::Left, Default::default());
            settle(cx);
        };
        let item_bounds = |ix: usize, cx: &mut VisualTestContext| {
            doc.read_with(cx, |d, cx| {
                d.preview.read(cx).list_state().bounds_for_item(ix)
            })
        };

        dump("complex init", cx);
        let b_list = item_bounds(2, cx).unwrap();
        let b_table = item_bounds(3, cx).unwrap();
        let b_after = item_bounds(4, cx).unwrap();
        let b_h2 = item_bounds(5, cx).unwrap();

        // A) Click table -> click math cell (col 1, row 1) -> type a char -> click paragraph after
        click(
            point(b_table.left() + px(140.), b_table.top() + px(55.)),
            cx,
        );
        dump("A1 after click math cell", cx);
        click(point(b_after.left() + px(40.), b_after.center().y), cx);
        dump("A2 after click paragraph after", cx);
        let t = doc.read_with(cx, |d, _| {
            d.live_editable.as_ref().map(|e| e.target.clone())
        });
        assert_eq!(t, Some(live::Target::Paragraph), "A2 failed");

        // B) Click table -> drag across TWO cells -> click heading below
        click(point(b_table.left() + px(40.), b_table.top() + px(55.)), cx);
        cx.simulate_mouse_down(
            point(b_table.left() + px(40.), b_table.top() + px(55.)),
            MouseButton::Left,
            Default::default(),
        );
        cx.simulate_mouse_move(
            point(b_table.left() + px(180.), b_table.top() + px(120.)),
            Some(MouseButton::Left),
            Default::default(),
        );
        cx.simulate_mouse_up(
            point(b_table.left() + px(180.), b_table.top() + px(120.)),
            MouseButton::Left,
            Default::default(),
        );
        settle(cx);
        dump("B1 after drag across cells", cx);
        click(point(b_h2.left() + px(40.), b_h2.center().y), cx);
        dump("B2 after click h2", cx);
        let t = doc.read_with(cx, |d, _| {
            d.live_editable.as_ref().map(|e| e.target.clone())
        });
        assert!(matches!(t, Some(live::Target::Heading(2))), "B2 failed");

        // C) Click table -> click formula list item ABOVE table!
        click(
            point(b_table.left() + px(140.), b_table.top() + px(55.)),
            cx,
        );
        dump("C1 in table", cx);
        click(point(b_list.left() + px(40.), b_list.top() + px(12.)), cx);
        dump("C2 after click list above", cx);
        let t = doc.read_with(cx, |d, _| {
            d.live_editable.as_ref().map(|e| e.target.clone())
        });
        assert_eq!(t, Some(live::Target::Paragraph), "C2 failed");

        // D) Click table -> simulate click in blank space RIGHT OF text on after paragraph
        click(
            point(b_table.left() + px(140.), b_table.top() + px(55.)),
            cx,
        );
        click(point(b_after.right() - px(20.), b_after.center().y), cx);
        dump("D after click right side of paragraph below", cx);
        let t = doc.read_with(cx, |d, _| {
            d.live_editable.as_ref().map(|e| e.target.clone())
        });
        assert_eq!(t, Some(live::Target::Paragraph), "D failed");

        // E) Click table -> simulate click with slight 2px jitter on heading below
        click(
            point(b_table.left() + px(140.), b_table.top() + px(55.)),
            cx,
        );
        let p = point(b_h2.left() + px(40.), b_h2.center().y);
        cx.simulate_mouse_down(p, MouseButton::Left, Default::default());
        cx.simulate_mouse_move(
            point(p.x + px(2.), p.y + px(1.)),
            Some(MouseButton::Left),
            Default::default(),
        );
        cx.simulate_mouse_up(
            point(p.x + px(2.), p.y + px(1.)),
            MouseButton::Left,
            Default::default(),
        );
        settle(cx);
        dump("E after jitter click h2", cx);
        let t = doc.read_with(cx, |d, _| {
            d.live_editable.as_ref().map(|e| e.target.clone())
        });
        assert!(matches!(t, Some(live::Target::Heading(2))), "E failed");

        // F) Click table -> scroll window slightly -> click paragraph after
        click(
            point(b_table.left() + px(140.), b_table.top() + px(55.)),
            cx,
        );
        doc.update(cx, |d, cx| {
            d.preview.read(cx).list_state().scroll_by(px(40.));
            cx.notify();
        });
        settle(cx);
        let b_after_scrolled = item_bounds(4, cx).unwrap();
        dump("F1 after scroll while in table", cx);
        click(
            point(
                b_after_scrolled.left() + px(40.),
                b_after_scrolled.center().y,
            ),
            cx,
        );
        dump("F2 after click paragraph after scroll", cx);
        let t = doc.read_with(cx, |d, _| {
            d.live_editable.as_ref().map(|e| e.target.clone())
        });
        assert_eq!(t, Some(live::Target::Paragraph), "F2 failed");
    }

    #[gpui_kit::test]
    fn live_preview_exits_table_before_redraw_and_after_simulated_frames(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::VisualTestContext;

        let md = concat!(
            "# Heading\n\n",
            "| Col A | Col B |\n",
            "| --- | --- |\n",
            "| cell one | cell two |\n",
            "| cell three | cell four |\n\n",
            "Outside paragraph text.\n",
        );

        let (doc, cx) = {
            cx.update(|cx| {
                gpui_kit::init(cx);
                crate::themes::init(
                    crate::settings::Settings {
                        layout: Layout::Live,
                        ..crate::settings::Settings::default()
                    },
                    cx,
                );
            });
            cx.add_window_view(|window, cx| {
                DocumentView::new(md.to_string(), None, LineEnding::Lf, window, cx)
            })
        };
        let cx: &mut VisualTestContext = cx;
        let settle = |cx: &mut VisualTestContext| {
            for _ in 0..8 {
                cx.run_until_parked();
                cx.update(|window, cx| {
                    window.draw(cx).clear(cx);
                    window.simulate_next_frame(cx);
                });
            }
        };
        settle(cx);

        let (table_bounds, outside) = doc.read_with(cx, |d, cx| {
            let list = d.preview.read(cx).list_state();
            let table = list.bounds_for_item(1).expect("table bounds");
            let para = list.bounds_for_item(2).expect("paragraph bounds");
            (table, point(para.left() + px(40.), para.center().y))
        });

        // Enter the table so inactive cells populate `cells` / `cell_geometry`.
        let inside = point(table_bounds.left() + px(40.), table_bounds.top() + px(55.));
        cx.simulate_mouse_down(inside, MouseButton::Left, Default::default());
        cx.simulate_mouse_up(inside, MouseButton::Left, Default::default());
        settle(cx);
        let entered = doc.read_with(cx, |d, _| {
            matches!(
                d.live_editable.as_ref().map(|e| &e.target),
                Some(live::Target::Cell { .. })
            )
        });
        assert!(entered, "expected to enter table first");

        // In a single update (before any redraw of the newly opened paragraph),
        // clicking outside MUST clear stale table cell hits and stay in the
        // paragraph when the next-frame placement callback runs.
        cx.update(|window, cx| {
            doc.update(cx, |d, cx| {
                d.live_press = Some(outside);
                d.live_click(outside, window, cx);
                assert_eq!(
                    d.live_editable.as_ref().map(|e| e.target.clone()),
                    Some(live::Target::Paragraph),
                    "live_click must open the outside paragraph"
                );
                assert!(
                    d.live_editor.read(cx).locate_hit(outside).is_none(),
                    "stale table cell geometry must not survive set_value"
                );
            });

            window.simulate_next_frame(cx);

            assert_eq!(
                doc.read(cx)
                    .live_editable
                    .as_ref()
                    .map(|e| e.target.clone()),
                Some(live::Target::Paragraph),
                "next-frame callback must not bounce back into the table"
            );
        });

        // Delivering subsequent draws/frames keeps editing in the paragraph.
        settle(cx);
        let final_target = doc.read_with(cx, |d, _| {
            d.live_editable.as_ref().map(|e| e.target.clone())
        });
        assert_eq!(
            final_target,
            Some(live::Target::Paragraph),
            "must remain in the paragraph after layout settles"
        );
    }

    #[gpui_kit::test]
    fn live_preview_selects_copies_and_replaces_across_list_items(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::VisualTestContext;

        let md = concat!(
            "Intro paragraph.\n\n",
            "1. First item\n",
            "   - Nested item\n",
            "2. Second item\n\n",
            "After paragraph.\n",
        );

        let (doc, cx) = {
            cx.update(|cx| {
                gpui_kit::init(cx);
                crate::themes::init(
                    crate::settings::Settings {
                        layout: Layout::Live,
                        ..crate::settings::Settings::default()
                    },
                    cx,
                );
            });
            cx.add_window_view(|window, cx| {
                DocumentView::new(md.to_string(), None, LineEnding::Lf, window, cx)
            })
        };
        let cx: &mut VisualTestContext = cx;
        let settle = |cx: &mut VisualTestContext| {
            for _ in 0..8 {
                cx.run_until_parked();
                cx.update(|window, cx| {
                    window.draw(cx).clear(cx);
                    window.simulate_next_frame(cx);
                });
            }
        };
        settle(cx);

        // Start editing the first item, then drag down past the list block's
        // rendered sibling items.
        let list_bounds = doc.read_with(cx, |d, cx| {
            d.preview
                .read(cx)
                .list_state()
                .bounds_for_item(1)
                .expect("list bounds")
        });
        let start = point(list_bounds.left() + px(48.), list_bounds.top() + px(12.));
        let end = point(list_bounds.left() + px(80.), list_bounds.bottom() - px(10.));

        // Option A: drag directly on a rendered (unfocused) list block.
        cx.simulate_mouse_down(start, MouseButton::Left, Default::default());
        cx.simulate_mouse_move(end, MouseButton::Left, Default::default());
        settle(cx);
        cx.simulate_mouse_up(end, MouseButton::Left, Default::default());
        settle(cx);

        let (selected, has_sel) = doc.read_with(cx, |d, cx| {
            let range = d.live_list_range();
            let text = range
                .as_ref()
                .and_then(|r| d.editor.read(cx).value().get(r.clone()).map(str::to_string));
            (text, range.is_some())
        });
        assert!(has_sel, "expected cross-item list selection after drag");
        let selected_text = selected.unwrap();
        assert!(
            selected_text.contains("Nested item") || selected_text.contains("\n"),
            "expected selection to span across list items, got {selected_text:?}"
        );

        // Copy must preserve Markdown list markers/indentation.
        doc.update(cx, |d, cx| {
            assert!(d.live_copy_list_selection(cx));
        });
        let copied = cx.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()));
        assert_eq!(copied.as_deref(), Some(selected_text.as_str()));

        // Simulate IME starting composition while the cross-item selection is
        // active: replaces the whole selection in one edit and keeps mark state.
        let live_editor = doc.read_with(cx, |d, _| d.live_editor.clone());
        cx.update(|window, cx| {
            live_editor.update(cx, |editor, cx| {
                editor.replace_and_mark_text_in_range(None, "你好", Some(2..2), window, cx);
            });
        });
        cx.run_until_parked();
        let imed_source = doc.read_with(cx, |d, cx| d.editor.read(cx).value().to_string());
        assert!(imed_source.contains("你好"), "{imed_source:?}");
        assert_ne!(imed_source, md);

        // A single Undo restores the exact original Markdown document.
        let undone = cx.update(|window, cx| {
            doc.update(cx, |d, cx| {
                assert!(d.live_history(false, window, cx));
                d.editor.read(cx).value().to_string()
            })
        });
        assert_eq!(undone, md);

        // Also verify Shift+Down extends from item 1 into the nested item.
        settle(cx);
        let first_offset = md.find("First item").unwrap() + "First item".len();
        cx.update(|window, cx| {
            doc.update(cx, |d, cx| {
                d.live_open_at(first_offset, window, cx);
            });
        });
        settle(cx);
        let extended = cx.update(|window, cx| {
            doc.update(cx, |d, cx| {
                assert!(d.live_select_extend(live::Direction::Down, window, cx));
                let range = d.live_list_range().expect("extended list selection");
                d.editor
                    .read(cx)
                    .value()
                    .get(range)
                    .unwrap_or_default()
                    .to_string()
            })
        });
        assert!(
            extended.contains("- "),
            "expected marker preserved: {extended:?}"
        );
    }

    #[gpui_kit::test]
    fn live_list_selection_survives_cjk_typing_reverse_drag_and_multi_step_ime(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::{EntityInputHandler as _, VisualTestContext};

        let md = concat!(
            "Intro.\n\n",
            "1. First item\n",
            "   - Nested item\n",
            "2. Second item\n\n",
            "After.\n",
        );

        let (doc, cx) = {
            cx.update(|cx| {
                gpui_kit::init(cx);
                crate::themes::init(
                    crate::settings::Settings {
                        layout: Layout::Live,
                        ..crate::settings::Settings::default()
                    },
                    cx,
                );
            });
            cx.add_window_view(|window, cx| {
                DocumentView::new(md.to_string(), None, LineEnding::Lf, window, cx)
            })
        };
        let cx: &mut VisualTestContext = cx;
        let settle = |cx: &mut VisualTestContext| {
            for _ in 0..8 {
                cx.run_until_parked();
                cx.update(|window, cx| {
                    window.draw(cx).clear(cx);
                    window.simulate_next_frame(cx);
                });
            }
        };
        settle(cx);

        // 1) Drag directly on the rendered list block, verify concealed clears.
        let list_bounds = doc.read_with(cx, |d, cx| {
            d.preview
                .read(cx)
                .list_state()
                .bounds_for_item(1)
                .expect("list bounds")
        });
        let start = point(list_bounds.left() + px(48.), list_bounds.top() + px(12.));
        let end = point(list_bounds.left() + px(80.), list_bounds.bottom() - px(10.));
        cx.simulate_mouse_down(start, MouseButton::Left, Default::default());
        cx.simulate_mouse_move(end, MouseButton::Left, Default::default());
        settle(cx);
        cx.simulate_mouse_up(end, MouseButton::Left, Default::default());
        settle(cx);
        let concealed_after_drag = doc.read_with(cx, |d, cx| d.live_editor.read(cx).is_concealed());
        assert!(
            !concealed_after_drag,
            "concealed must clear after list drag"
        );

        // 2) Full multi-step IME sequence: n -> ni -> 你 -> Undo -> Redo.
        let selected_range = doc.read_with(cx, |d, _| d.live_list_range().expect("list sel"));
        let expected_after_n = {
            let mut s = md.to_string();
            s.replace_range(selected_range.clone(), "n");
            s
        };
        let expected_after_ni = {
            let mut s = md.to_string();
            s.replace_range(selected_range.clone(), "ni");
            s
        };
        let expected_after_commit = {
            let mut s = md.to_string();
            s.replace_range(selected_range.clone(), "你");
            s
        };
        let live_editor = doc.read_with(cx, |d, _| d.live_editor.clone());

        cx.update(|window, cx| {
            live_editor.update(cx, |editor, cx| {
                editor.replace_and_mark_text_in_range(None, "n", Some(1..1), window, cx);
            });
        });
        cx.run_until_parked();
        assert_eq!(
            doc.read_with(cx, |d, cx| d.editor.read(cx).value().to_string()),
            expected_after_n
        );
        assert!(doc.read_with(cx, |d, cx| d.live_editor.read(cx).is_marked()));

        cx.update(|window, cx| {
            live_editor.update(cx, |editor, cx| {
                editor.replace_and_mark_text_in_range(None, "ni", Some(2..2), window, cx);
            });
        });
        cx.run_until_parked();
        assert_eq!(
            doc.read_with(cx, |d, cx| d.editor.read(cx).value().to_string()),
            expected_after_ni
        );
        assert!(doc.read_with(cx, |d, cx| d.live_editor.read(cx).is_marked()));

        cx.update(|window, cx| {
            live_editor.update(cx, |editor, cx| {
                editor.replace_text_in_range(None, "你", window, cx);
            });
        });
        cx.run_until_parked();
        assert_eq!(
            doc.read_with(cx, |d, cx| d.editor.read(cx).value().to_string()),
            expected_after_commit
        );
        assert!(!doc.read_with(cx, |d, cx| d.live_editor.read(cx).is_marked()));

        // One single Undo restores original md; one Redo restores "你".
        let undone = cx.update(|window, cx| {
            doc.update(cx, |d, cx| {
                assert!(d.live_history(false, window, cx));
                d.editor.read(cx).value().to_string()
            })
        });
        assert_eq!(undone, md);
        let redone = cx.update(|window, cx| {
            doc.update(cx, |d, cx| {
                assert!(d.live_history(true, window, cx));
                d.editor.read(cx).value().to_string()
            })
        });
        assert_eq!(redone, expected_after_commit);

        // 3) Reset to original doc, type a CJK char in item 1 (same_place fast
        // path updates focus), then drag across items and reverse back past
        // the anchor without stalling.
        cx.update(|window, cx| {
            doc.update(cx, |d, cx| {
                d.load_text(md.to_string(), None, LineEnding::Lf, window, cx);
                d.live_open_at(md.find("First").unwrap(), window, cx);
            });
        });
        settle(cx);
        cx.update(|window, cx| {
            live_editor.update(cx, |editor, cx| {
                editor.replace_text_in_range(None, "中", window, cx);
            });
        });
        settle(cx);
        let (focus, expected_block) = doc.read_with(cx, |d, cx| {
            let src = d.editor.read(cx).value();
            let (_, lists, _) = live::blocks_lists_and_editables(&src);
            (d.live_state.focus(), lists.into_iter().next())
        });
        assert_eq!(
            focus, expected_block,
            "same_place fast path must keep live_state.focus() in sync"
        );

        // Verify dragging back through anchor (head == anchor) never stalls.
        doc.update(cx, |d, cx| {
            let block = expected_block.clone().unwrap();
            let anchor = block.start + 6;
            d.live_list_dragging = true;
            d.set_live_list_selection(
                Some(LiveListSelection {
                    block: block.clone(),
                    anchor,
                    head: anchor + 8,
                    goal_x: None,
                }),
                cx,
            );
            d.set_live_list_selection(
                Some(LiveListSelection {
                    block: block.clone(),
                    anchor,
                    head: anchor,
                    goal_x: None,
                }),
                cx,
            );
            assert!(
                d.live_list_selection.is_some(),
                "must keep anchor while dragging through anchor == head"
            );
            assert!(d.live_list_range().is_none());
            d.set_live_list_selection(
                Some(LiveListSelection {
                    block,
                    anchor,
                    head: anchor - 3,
                    goal_x: None,
                }),
                cx,
            );
            assert_eq!(d.live_list_range(), Some(anchor - 3..anchor));
            d.finish_list_drag(cx);
        });
    }

    #[gpui_kit::test]
    fn preview_find_matches_navigates_closes_and_rejects_replace(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::VisualTestContext;
        use std::sync::{Arc, Mutex};

        let md = "Alpha one\n\nalpha two\n\nALPHA three\n";
        let (doc, notifications, cx) = {
            cx.update(|cx| {
                gpui_kit::init(cx);
                crate::themes::init(
                    crate::settings::Settings {
                        layout: Layout::Preview,
                        ..crate::settings::Settings::default()
                    },
                    cx,
                );
            });
            let notes: Arc<Mutex<Vec<SharedString>>> = Arc::default();
            let notes_sub = notes.clone();
            let (doc, cx) = cx.add_window_view(|window, cx| {
                let doc = DocumentView::new(md.to_string(), None, LineEnding::Lf, window, cx);
                doc
            });
            let _sub = cx.update(|_, cx| {
                cx.subscribe(&doc, move |_, event: &DocumentEvent, _| {
                    let DocumentEvent::Notify(msg) = event;
                    notes_sub.lock().unwrap().push(msg.clone());
                })
            });
            std::mem::forget(_sub);
            (doc, notes, cx)
        };
        let cx: &mut VisualTestContext = cx;
        let settle = |cx: &mut VisualTestContext| {
            for _ in 0..4 {
                cx.run_until_parked();
                cx.update(|window, cx| {
                    window.draw(cx).clear(cx);
                    window.simulate_next_frame(cx);
                });
            }
        };
        settle(cx);

        // Replace is unavailable in Preview and must not touch hidden editor.
        cx.update(|window, cx| {
            doc.update(cx, |d, cx| d.find(true, window, cx));
        });
        assert_eq!(notifications.lock().unwrap().len(), 1);
        doc.read_with(cx, |d, cx| {
            assert!(d.preview_find.is_none());
            assert!(!d.editor.read(cx).search_session().is_active());
        });

        // Open Find and type "alpha" via InputState (exercises InputEvent::Change).
        cx.update(|window, cx| {
            doc.update(cx, |d, cx| d.find(false, window, cx));
        });
        settle(cx);
        let input = doc.read_with(cx, |d, _| {
            d.preview_find.as_ref().expect("preview_find").input.clone()
        });
        cx.update(|window, cx| {
            input.update(cx, |input, cx| {
                input.replace_text_in_range(None, "alpha", window, cx);
            });
        });
        settle(cx);

        doc.read_with(cx, |d, _| {
            let find = d.preview_find.as_ref().unwrap();
            assert!(find.open);
            assert_eq!(find.state.len(), 3);
            assert_eq!(find.state.current_match().map(|(ix, _, _)| ix), Some(0));
            assert_eq!(d.source().as_ref(), md);
            assert!(!d.is_dirty());
        });

        // Enter moves forward; Shift+Enter moves backward and wraps.
        cx.simulate_keystrokes("enter");
        settle(cx);
        doc.read_with(cx, |d, _| {
            assert_eq!(
                d.preview_find
                    .as_ref()
                    .unwrap()
                    .state
                    .current_match()
                    .map(|(ix, _, _)| ix),
                Some(1)
            );
        });

        cx.simulate_keystrokes("shift-enter");
        settle(cx);
        doc.read_with(cx, |d, _| {
            assert_eq!(
                d.preview_find
                    .as_ref()
                    .unwrap()
                    .state
                    .current_match()
                    .map(|(ix, _, _)| ix),
                Some(0)
            );
        });

        cx.simulate_keystrokes("shift-enter");
        settle(cx);
        doc.read_with(cx, |d, _| {
            assert_eq!(
                d.preview_find
                    .as_ref()
                    .unwrap()
                    .state
                    .current_match()
                    .map(|(ix, _, _)| ix),
                Some(2)
            );
        });

        // Escape closes the bar and clears snapshot state without mutating document.
        cx.simulate_keystrokes("escape");
        settle(cx);
        doc.read_with(cx, |d, _| {
            let find = d.preview_find.as_ref().unwrap();
            assert!(!find.open);
            assert!(find.last_rendered.is_none());
            assert!(find.last_source.is_none());
            assert!(!find.state.has_text());
            assert_eq!(find.state.len(), 0);
            assert_eq!(find.state.query(), "alpha");
            assert_eq!(d.source().as_ref(), md);
            assert!(!d.is_dirty());
        });
    }

    #[gpui_kit::test]
    fn live_find_navigates_without_closing_editor_or_mutating_source(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::VisualTestContext;
        use std::sync::{Arc, Mutex};

        let md = "First alpha hit and second alpha hit.\n\nThird alpha paragraph.\n";
        let (doc, notifications, cx) = {
            cx.update(|cx| {
                gpui_kit::init(cx);
                crate::themes::init(
                    crate::settings::Settings {
                        layout: Layout::Live,
                        ..crate::settings::Settings::default()
                    },
                    cx,
                );
            });
            let notes: Arc<Mutex<Vec<SharedString>>> = Arc::default();
            let notes_sub = notes.clone();
            let (doc, cx) = cx.add_window_view(|window, cx| {
                DocumentView::new(md.to_string(), None, LineEnding::Lf, window, cx)
            });
            let _sub = cx.update(|_, cx| {
                cx.subscribe(&doc, move |_, event: &DocumentEvent, _| {
                    let DocumentEvent::Notify(msg) = event;
                    notes_sub.lock().unwrap().push(msg.clone());
                })
            });
            std::mem::forget(_sub);
            (doc, notes, cx)
        };
        let cx: &mut VisualTestContext = cx;
        let settle = |cx: &mut VisualTestContext| {
            for _ in 0..4 {
                cx.run_until_parked();
                cx.update(|window, cx| {
                    window.draw(cx).clear(cx);
                    window.simulate_next_frame(cx);
                });
            }
        };
        settle(cx);

        cx.update(|window, cx| {
            doc.update(cx, |d, cx| d.live_open_at(0, window, cx));
        });
        settle(cx);
        let (rev_before, undo_before, editable_before) = doc.read_with(cx, |d, _| {
            (
                d.revision(),
                d.live_undo.len(),
                d.live_editable.as_ref().map(|e| e.range.clone()),
            )
        });
        assert!(editable_before.is_some());

        // Replace emits Notify without touching hidden editor or live state.
        cx.update(|window, cx| {
            doc.update(cx, |d, cx| d.find(true, window, cx));
        });
        assert_eq!(notifications.lock().unwrap().len(), 1);
        doc.read_with(cx, |d, cx| {
            assert!(!d.editor.read(cx).search_session().is_active());
            assert_eq!(
                d.live_editable.as_ref().map(|e| e.range.clone()),
                editable_before
            );
        });

        cx.update(|window, cx| {
            doc.update(cx, |d, cx| d.find(false, window, cx));
        });
        settle(cx);
        let input = doc.read_with(cx, |d, _| d.preview_find.as_ref().unwrap().input.clone());
        cx.update(|window, cx| {
            input.update(cx, |input, cx| {
                input.replace_text_in_range(None, "alpha", window, cx);
            });
        });
        settle(cx);

        let snippet_0 = doc.read_with(cx, |d, _| {
            let find = d.preview_find.as_ref().unwrap();
            assert_eq!(find.state.len(), 3);
            assert_eq!(find.state.current_match().map(|(ix, _, _)| ix), Some(0));
            find.snippet.clone()
        });
        assert!(
            snippet_0.is_some(),
            "match inside active live block should expose a context snippet"
        );

        cx.simulate_keystrokes("enter");
        settle(cx);
        let snippet_1 = doc.read_with(cx, |d, _| {
            let find = d.preview_find.as_ref().unwrap();
            assert_eq!(find.state.current_match().map(|(ix, _, _)| ix), Some(1));
            find.snippet.clone()
        });
        assert!(snippet_1.is_some());
        assert_ne!(snippet_0, snippet_1);

        cx.simulate_keystrokes("enter");
        settle(cx);
        doc.read_with(cx, |d, _| {
            let find = d.preview_find.as_ref().unwrap();
            assert_eq!(find.state.current_match().map(|(ix, _, _)| ix), Some(2));
            assert_eq!(d.revision(), rev_before);
            assert_eq!(d.live_undo.len(), undo_before);
            assert_eq!(
                d.live_editable.as_ref().map(|e| e.range.clone()),
                editable_before
            );
            assert_eq!(d.source().as_ref(), md);
            assert!(!d.is_dirty());
        });

        cx.simulate_keystrokes("escape");
        settle(cx);
        doc.read_with(cx, |d, _| {
            assert!(!d.preview_find.as_ref().unwrap().open);
            assert_eq!(
                d.live_editable.as_ref().map(|e| e.range.clone()),
                editable_before
            );
        });
    }

    #[gpui_kit::test]
    fn preview_context_menu_copy_writes_snapshotted_selection(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::VisualTestContext;

        let md = "Hello preview world\n";
        let (doc, cx) = {
            cx.update(|cx| {
                gpui_kit::init(cx);
                crate::themes::init(
                    crate::settings::Settings {
                        layout: Layout::Preview,
                        ..crate::settings::Settings::default()
                    },
                    cx,
                );
            });
            cx.add_window_view(|window, cx| {
                DocumentView::new(md.to_string(), None, LineEnding::Lf, window, cx)
            })
        };
        let cx: &mut VisualTestContext = cx;
        let settle = |cx: &mut VisualTestContext| {
            for _ in 0..4 {
                cx.run_until_parked();
                cx.update(|window, cx| {
                    window.draw(cx).clear(cx);
                    window.simulate_next_frame(cx);
                });
            }
        };
        settle(cx);

        doc.update(cx, |d, cx| {
            d.preview.update(cx, |preview, cx| preview.select_all(cx));
        });
        settle(cx);
        let expected = doc.read_with(cx, |d, cx| d.preview.read(cx).selected_text());
        assert!(expected.contains("Hello preview world"), "{expected:?}");

        let center = doc.read_with(cx, |d, cx| d.preview.read(cx).bounds().center());
        cx.simulate_event(MouseDownEvent {
            button: MouseButton::Right,
            position: center,
            modifiers: Default::default(),
            click_count: 1,
            first_mouse: false,
        });
        settle(cx);

        // Even if the live selection is cleared before the menu item fires,
        // Copy writes the selection snapshotted when the menu opened.
        doc.update(cx, |d, cx| {
            d.preview
                .update(cx, |preview, cx| preview.clear_selection(cx));
        });
        cx.simulate_keystrokes("down enter");
        cx.run_until_parked();

        let copied = cx.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()));
        assert_eq!(copied.as_deref(), Some(expected.as_str()));
    }

    #[gpui_kit::test]
    fn editor_and_split_find_open_editor_search(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::VisualTestContext;

        let (doc, cx) = {
            cx.update(|cx| {
                gpui_kit::init(cx);
                crate::themes::init(
                    crate::settings::Settings {
                        layout: Layout::Editor,
                        ..crate::settings::Settings::default()
                    },
                    cx,
                );
            });
            cx.add_window_view(|window, cx| {
                DocumentView::new(
                    "hello world\n".to_string(),
                    None,
                    LineEnding::Lf,
                    window,
                    cx,
                )
            })
        };
        let cx: &mut VisualTestContext = cx;
        cx.run_until_parked();

        cx.update(|window, cx| {
            doc.update(cx, |d, cx| d.find(false, window, cx));
        });
        doc.read_with(cx, |d, cx| {
            let session = d.editor.read(cx).search_session();
            assert!(session.is_active());
            assert!(!session.replace_mode);
            assert!(d.preview_find.is_none());
        });

        // Switch to Split, set scroll driver to Preview, then invoke Replace.
        cx.update(|_, cx| {
            AppSettings::update(cx, |settings| settings.layout = Layout::Split);
        });
        cx.run_until_parked();
        cx.update(|window, cx| {
            doc.update(cx, |d, cx| {
                d.set_scroll_driver(ScrollDriver::Preview);
                d.find(true, window, cx);
            });
        });
        doc.read_with(cx, |d, cx| {
            let session = d.editor.read(cx).search_session();
            assert!(session.is_active());
            assert!(session.replace_mode);
            assert_eq!(d.scroll_driver, ScrollDriver::Editor);
            assert!(d.preview_find.is_none());
        });
    }

    #[gpui_kit::test]
    fn mode_aware_hydration_toggles_preview_and_highlighter(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::VisualTestContext;

        let md = "# Title\n\nSome **bold** paragraph.\n";
        let (doc, cx) = {
            cx.update(|cx| {
                gpui_kit::init(cx);
                crate::themes::init(
                    crate::settings::Settings {
                        layout: Layout::Editor,
                        ..crate::settings::Settings::default()
                    },
                    cx,
                );
            });
            cx.add_window_view(|window, cx| {
                DocumentView::new(md.to_string(), None, LineEnding::Lf, window, cx)
            })
        };
        let cx: &mut VisualTestContext = cx;
        let settle = |cx: &mut VisualTestContext| {
            for _ in 0..4 {
                cx.run_until_parked();
                cx.update(|window, cx| {
                    window.draw(cx).clear(cx);
                    window.simulate_next_frame(cx);
                });
            }
        };
        settle(cx);

        // Editor mode: highlighter active, preview stays empty & stale.
        doc.read_with(cx, |d, cx| {
            assert!(!d.is_hibernated());
            assert!(d.is_editor_highlighted());
            assert!(d.is_preview_stale());
            assert_eq!(d.preview_text(cx), "");
        });

        // Switch to Live mode: highlighter dropped, preview hydrated.
        cx.update(|_, cx| {
            AppSettings::update(cx, |settings| settings.layout = Layout::Live);
        });
        settle(cx);
        doc.read_with(cx, |d, cx| {
            assert!(!d.is_hibernated());
            assert!(!d.is_editor_highlighted());
            assert!(!d.is_preview_stale());
            assert!(d.syntax_decorations.is_none());
            assert_eq!(d.preview_text(cx), md);
        });

        // Switch back to Editor mode: highlighter restored, preview released.
        cx.update(|_, cx| {
            AppSettings::update(cx, |settings| settings.layout = Layout::Editor);
        });
        settle(cx);
        doc.read_with(cx, |d, cx| {
            assert!(d.is_editor_highlighted());
            assert!(d.is_preview_stale());
            assert_eq!(d.preview_text(cx), "");
        });
    }

    #[gpui_kit::test]
    fn hibernated_reload_keeps_tab_hibernated_and_marks_preview_stale(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::VisualTestContext;

        let (doc, cx) = {
            cx.update(|cx| {
                gpui_kit::init(cx);
                crate::themes::init(
                    crate::settings::Settings {
                        layout: Layout::Split,
                        ..crate::settings::Settings::default()
                    },
                    cx,
                );
            });
            cx.add_window_view(|window, cx| {
                DocumentView::new_with_active(
                    "# Initial\n".to_string(),
                    None,
                    LineEnding::Lf,
                    false,
                    window,
                    cx,
                )
            })
        };
        let cx: &mut VisualTestContext = cx;
        let settle = |cx: &mut VisualTestContext| {
            for _ in 0..4 {
                cx.run_until_parked();
                cx.update(|window, cx| {
                    window.draw(cx).clear(cx);
                    window.simulate_next_frame(cx);
                });
            }
        };
        settle(cx);

        doc.read_with(cx, |d, cx| {
            assert!(d.is_hibernated());
            assert!(d.is_preview_stale());
            assert!(!d.is_editor_highlighted());
            assert_eq!(d.preview_text(cx), "");
            assert_eq!(d.source().as_ref(), "# Initial\n");
        });

        // Reload on hibernated tab updates source & analysis without waking.
        cx.update(|window, cx| {
            doc.update(cx, |d, cx| {
                d.reload("# Updated\n\nBody".to_string(), LineEnding::Lf, window, cx);
            });
        });
        settle(cx);
        doc.read_with(cx, |d, cx| {
            assert!(d.is_hibernated());
            assert!(d.is_preview_stale());
            assert!(!d.is_editor_highlighted());
            assert_eq!(d.preview_text(cx), "");
            assert_eq!(d.source().as_ref(), "# Updated\n\nBody");
            assert_eq!(d.analysis().outline.len(), 1);
            assert_eq!(d.analysis().outline[0].text, "Updated");
        });

        // Waking hydrates preview and highlighter for Split mode.
        cx.update(|window, cx| {
            doc.update(cx, |d, cx| d.set_active(true, window, cx));
        });
        settle(cx);
        doc.read_with(cx, |d, cx| {
            assert!(!d.is_hibernated());
            assert!(!d.is_preview_stale());
            assert!(d.is_editor_highlighted());
            assert_eq!(d.preview_text(cx), "# Updated\n\nBody");
        });
    }

    #[gpui_kit::test]
    fn large_doc_enters_protective_mode_and_can_opt_in(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::VisualTestContext;

        let para = "word".repeat(2000);
        let mut large_md = String::with_capacity(LARGE_DOC_BYTES + 16 * 1024);
        large_md.push_str("# Large Doc\n\n");
        while large_md.len() < LARGE_DOC_BYTES {
            large_md.push_str(&para);
            large_md.push_str("\n\n");
        }
        assert!(large_md.len() >= LARGE_DOC_BYTES);

        let (doc, cx) = {
            cx.update(|cx| {
                gpui_kit::init(cx);
                crate::themes::init(
                    crate::settings::Settings {
                        layout: Layout::Split,
                        ..crate::settings::Settings::default()
                    },
                    cx,
                );
            });
            cx.add_window_view(|window, cx| {
                DocumentView::new(large_md.clone(), None, LineEnding::Lf, window, cx)
            })
        };
        let cx: &mut VisualTestContext = cx;
        let settle = |cx: &mut VisualTestContext| {
            for _ in 0..4 {
                cx.run_until_parked();
                cx.update(|window, cx| {
                    window.draw(cx).clear(cx);
                    window.simulate_next_frame(cx);
                });
            }
        };
        settle(cx);

        doc.read_with(cx, |d, cx| {
            assert!(d.is_large_protected());
            assert!(d.is_preview_stale());
            assert!(!d.is_editor_highlighted());
            assert_eq!(d.preview_text(cx), "");
            assert!(!d.analysis_has_syntax);
            assert!(d.analysis().syntax_spans.is_empty());
            assert_eq!(d.analysis().outline.len(), 1);
            assert_eq!(d.analysis().outline[0].text, "Large Doc");
        });

        // Opting in restores highlighter and preview hydration.
        cx.update(|window, cx| {
            doc.update(cx, |d, cx| d.enable_large_preview(window, cx));
        });
        settle(cx);
        doc.read_with(cx, |d, cx| {
            assert!(!d.is_large_protected());
            assert!(!d.is_preview_stale());
            assert!(d.is_editor_highlighted());
            assert_eq!(d.preview_text(cx), large_md);
        });

        // Hibernate + wake preserves the session opt-in.
        cx.update(|window, cx| {
            doc.update(cx, |d, cx| d.set_active(false, window, cx));
        });
        cx.update(|window, cx| {
            doc.update(cx, |d, cx| d.set_active(true, window, cx));
        });
        settle(cx);
        doc.read_with(cx, |d, _| {
            assert!(!d.is_large_protected());
        });

        // Loading a brand-new large document re-enables protective mode.
        cx.update(|window, cx| {
            doc.update(cx, |d, cx| {
                d.load_text(large_md.clone(), None, LineEnding::Lf, window, cx);
            });
        });
        settle(cx);
        doc.read_with(cx, |d, cx| {
            assert!(d.is_large_protected());
            assert!(d.is_preview_stale());
            assert!(!d.is_editor_highlighted());
            assert_eq!(d.preview_text(cx), "");
        });
    }
}
