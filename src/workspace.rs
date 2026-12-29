//! The window: title bar, open documents (as tabs when enabled), the file
//! and outline sidebars, and the status bar. It routes commands to the
//! document showing, asks before unsaved changes are lost, notices files
//! changed by other programs, and remembers the session.

use std::{
    cell::{Cell, RefCell},
    collections::HashSet,
    ops::Range,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    time::Duration,
};

use gpui_kit::{
    Anchor, AnyWindowHandle, App, AppContext as _, Bounds, Context, DismissEvent, DragMoveEvent,
    Entity, EntityId, ExternalPaths, FocusHandle, Focusable, FontWeight, InteractiveElement as _,
    IntoElement, MouseButton, MouseDownEvent, MouseUpEvent, ParentElement as _, PathPromptOptions,
    Pixels, Point, Render, ScrollHandle, SharedString, StatefulInteractiveElement as _,
    Styled as _, Subscription, Task, UniformListScrollHandle, WeakEntity, Window, WindowBounds,
    WindowControlArea, WindowKind, WindowOptions, anchored,
    assets::IconName,
    component::{
        ActiveTheme as _, ElementExt as _, GlobalState, Icon, IndexPath, Selectable as _,
        Sizable as _, TitleBar, WindowExt as _,
        button::{Button, ButtonGroup, ButtonVariants as _},
        checkbox::Checkbox,
        command::{Command, CommandItem, CommandState},
        dialog::DialogFooter,
        h_flex,
        input::{Escape, Input, InputState, Replace, Search},
        link::Link,
        menu::{AppMenuBar, ContextMenuExt as _, DropdownMenu as _, PopupMenu, PopupMenuItem},
        notification::Notification,
        radio::RadioGroup,
        resizable::{h_resizable, resizable_panel},
        scroll::ScrollableElement as _,
        status_bar::StatusBar,
        switch::Switch,
        tooltip::Tooltip,
        v_flex,
    },
    deferred, div, point,
    prelude::FluentBuilder as _,
    px, rems, rgb, size, uniform_list,
};

use crate::{
    actions::*,
    analysis::{Analysis, content_hash},
    default_app, diagram_viewer,
    document::{self, LineEnding, display_name, is_markdown_path},
    document_view::{DocumentEvent, DocumentView},
    docx, export,
    file_tree::{self, FileTree, FileTreeEvent},
    format, i18n,
    links::{self, LinkTarget},
    pdf::{self, Paper},
    rich_copy,
    session::{self, DiskStamp, Session, SessionDocument, WindowPlacement},
    settings::{Appearance, Layout, LinkPlacement, MathOverflow, clamp_font_size},
    spell,
    themes::{self, AppSettings},
};

/// Shown when Malgel starts for the first time.
const WELCOME: &str = include_str!("welcome.md");
/// How often open files and the file sidebar are checked for changes made
/// by other programs.
const WATCH_INTERVAL: Duration = Duration::from_secs(2);

/// What to do once unsaved changes have been saved or discarded.
#[derive(Clone)]
enum AfterConfirm {
    NewFile,
    /// Open the file picker. When `Some(id)`, the user already chose to
    /// discard unsaved changes on that document.
    OpenDialog(Option<EntityId>),
    OpenPath(PathBuf),
    /// Replace the active document after confirming unsaved changes.
    ReplacePath(PathBuf),
    /// Open a linked document in place of the current one, at a heading.
    OpenLink(PathBuf, Option<String>),
    CloseDocument(EntityId),
    CloseWindow,
    Quit,
}

/// Where a document being opened goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Placement {
    /// A new tab when tabs are on, otherwise in place of the current
    /// document.
    Default,
    NewTab,
    ReplaceActive,
}

/// Which drop area the dragged Markdown file is currently over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DropZone {
    NewTab,
    Replace,
}

/// Payload carried while dragging a tab within or out of a workspace.
#[derive(Clone)]
struct DraggedTab {
    source: WeakEntity<Workspace>,
    source_window: AnyWindowHandle,
    doc_id: EntityId,
    name: SharedString,
}

/// Compact pill preview drawn under the pointer while dragging a tab.
struct DraggedTabPreview {
    name: SharedString,
}

impl Render for DraggedTabPreview {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        h_flex()
            .h(px(28.))
            .max_w(px(220.))
            .px_3()
            .rounded_md()
            .border_1()
            .border_color(theme.primary)
            .bg(theme.tab_active.opacity(0.95))
            .text_color(theme.tab_active_foreground)
            .text_sm()
            .font_weight(FontWeight::MEDIUM)
            .shadow_md()
            .child(div().truncate().child(self.name.clone()))
    }
}

/// Given a list of length `len`, return the final index of the item at `from`
/// when dropped before (`after == false`) or after (`after == true`) the item
/// at `target` (both indices prior to removal).
fn compute_insert_index(len: usize, from: usize, target: usize, after: bool) -> usize {
    if len <= 1 || from >= len || target >= len {
        return from.min(len.saturating_sub(1));
    }
    let mut insert_at = if after { target + 1 } else { target };
    if from < insert_at {
        insert_at -= 1;
    }
    insert_at.min(len - 1)
}

/// Resolve a window-local drop point inside a target workspace into an
/// optional tab anchor and whether to insert after it.
fn insert_target_for_local_pos(
    tabs: &[(EntityId, Bounds<Pixels>)],
    local_pos: Point<Pixels>,
) -> (Option<EntityId>, bool) {
    for &(id, bounds) in tabs {
        if bounds.contains(&local_pos) {
            return (Some(id), local_pos.x >= bounds.center().x);
        }
    }
    (None, true)
}

/// Tracks all open workspace windows alongside their inner `Workspace` entity
/// because `gpui_kit::open_window` wraps root views in `base::Root` (so
/// `AnyWindowHandle::downcast::<Workspace>()` always returns `None`).
#[derive(Default)]
struct OpenWorkspaces(Vec<(AnyWindowHandle, WeakEntity<Workspace>)>);
impl gpui_kit::Global for OpenWorkspaces {}

fn register_open_workspace(handle: AnyWindowHandle, ws: WeakEntity<Workspace>, cx: &mut App) {
    let live: HashSet<AnyWindowHandle> = cx.windows().into_iter().collect();
    let entry = cx.default_global::<OpenWorkspaces>();
    entry
        .0
        .retain(|(h, w)| live.contains(h) && *h != handle && w.upgrade().is_some());
    entry.0.push((handle, ws));
}

fn live_other_workspaces(
    source_handle: AnyWindowHandle,
    cx: &mut App,
) -> Vec<(AnyWindowHandle, WeakEntity<Workspace>)> {
    let live: HashSet<AnyWindowHandle> = cx.windows().into_iter().collect();
    let entry = cx.default_global::<OpenWorkspaces>();
    entry
        .0
        .retain(|(h, w)| live.contains(h) && w.upgrade().is_some());
    entry
        .0
        .iter()
        .filter(|(h, _)| *h != source_handle)
        .cloned()
        .collect()
}

/// What the watcher found for one open file.
enum DiskChange {
    Missing,
    Changed {
        text: String,
        line_ending: LineEnding,
        stamp: Option<DiskStamp>,
    },
    Touched(Option<DiskStamp>),
}

pub struct Workspace {
    focus_handle: FocusHandle,
    documents: Vec<Entity<DocumentView>>,
    active: usize,
    headings: Entity<CommandState>,
    outline_scroll: UniformListScrollHandle,
    tab_scroll: ScrollHandle,
    file_tree: Entity<FileTree>,
    app_menu_bar: Entity<AppMenuBar>,

    window_title: String,
    detached: bool,
    closing: bool,
    /// Documents whose unsaved changes the user chose to discard while
    /// closing.
    discarded: HashSet<EntityId>,
    /// Files changed on disk that are waiting for the user to decide.
    pending_disk_prompt: HashSet<EntityId>,
    last_session: Option<Session>,
    dragging_markdown: bool,
    drop_zone: Option<DropZone>,
    tab_insert: Option<(EntityId, bool)>,
    dragging_tab_detach: bool,
    merge_hover: bool,
    cross_window_hover: Option<(AnyWindowHandle, WeakEntity<Workspace>)>,
    tab_bounds: Rc<RefCell<Vec<(EntityId, Bounds<Pixels>)>>>,
    tab_bar_bounds: Rc<RefCell<Option<Bounds<Pixels>>>>,
    pending_tab_drag: Option<(EntityId, Point<Pixels>)>,
    appearance_menu: Option<Entity<PopupMenu>>,
    appearance_menu_bounds: Rc<Cell<Bounds<Pixels>>>,
    _appearance_menu_sub: Option<Subscription>,
    _watch_task: Task<()>,
    document_subscriptions: Vec<(EntityId, Vec<Subscription>)>,
    _subscriptions: Vec<Subscription>,
}

impl Workspace {
    /// A workspace restoring the last session (when enabled) and opening
    /// `paths`.
    pub fn new(
        paths: Vec<PathBuf>,
        app_menu_bar: Entity<AppMenuBar>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let settings = AppSettings::get(cx).clone();
        let mut this = Self::build_base(app_menu_bar, false, window, cx);
        this.restore(paths, &settings, window, cx);
        this
    }

    /// A detached workspace hosting a single existing `doc` without loading
    /// or overwriting the main window's session.
    pub fn new_with_document(
        doc: Entity<DocumentView>,
        app_menu_bar: Entity<AppMenuBar>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut this = Self::build_base(app_menu_bar, true, window, cx);
        this.add_document(doc, true, window, cx);
        this.focus_active(window, cx);
        this.sync_file_tree(cx);
        this
    }

    fn build_base(
        app_menu_bar: Entity<AppMenuBar>,
        detached: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        register_open_workspace(window.window_handle(), cx.weak_entity(), cx);
        let headings = cx.new(|cx| CommandState::new(window, cx));
        let file_tree = cx.new(|_| FileTree::new());

        let subscriptions = vec![
            cx.subscribe_in(
                &file_tree,
                window,
                |this, _, event, window, cx| match event {
                    FileTreeEvent::Open(path) => this.open_paths(vec![path.clone()], window, cx),
                    FileTreeEvent::Moved { from, to } => this.files_moved(from, to, window, cx),
                    FileTreeEvent::Deleted(path) => this.files_deleted(path, window, cx),
                    FileTreeEvent::Error(message) => this.notify_error(message.clone(), window, cx),
                },
            ),
            cx.observe_global_in::<AppSettings>(window, |this, window, cx| {
                this.on_settings_changed(window, cx);
                cx.notify();
            }),
            cx.observe_window_appearance(window, |_, window, cx| {
                if AppSettings::get(cx).appearance == Appearance::System {
                    themes::apply(Some(window), cx);
                }
            }),
            cx.observe_window_bounds(window, |this, window, cx| this.save_session(window, cx)),
        ];

        // Ask before a window with unsaved changes closes.
        let weak = cx.weak_entity();
        window.on_window_should_close(cx, move |window, cx| {
            weak.update(cx, |this, cx| this.request_close(window, cx))
                .unwrap_or(true)
        });

        let watch_task = cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(WATCH_INTERVAL).await;
                if this
                    .update_in(cx, |this, window, cx| this.check_disk(window, cx))
                    .is_err()
                {
                    break;
                }
            }
        });

        Self {
            focus_handle: cx.focus_handle(),
            documents: Vec::new(),
            active: 0,
            headings,
            outline_scroll: UniformListScrollHandle::new(),
            tab_scroll: ScrollHandle::new(),
            file_tree,
            app_menu_bar,
            window_title: String::new(),
            detached,
            closing: false,
            discarded: HashSet::new(),
            pending_disk_prompt: HashSet::new(),
            last_session: None,
            dragging_markdown: false,
            drop_zone: None,
            tab_insert: None,
            dragging_tab_detach: false,
            merge_hover: false,
            cross_window_hover: None,
            tab_bounds: Rc::new(RefCell::new(Vec::new())),
            tab_bar_bounds: Rc::new(RefCell::new(None)),
            pending_tab_drag: None,
            appearance_menu: None,
            appearance_menu_bounds: Rc::new(Cell::new(Bounds::default())),
            _appearance_menu_sub: None,
            _watch_task: watch_task,
            document_subscriptions: Vec::new(),
            _subscriptions: subscriptions,
        }
    }

    /// Reopen the last session's documents and anything recovered after a
    /// crash, then the files asked for.
    fn restore(
        &mut self,
        paths: Vec<PathBuf>,
        settings: &crate::settings::Settings,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let previous = Session::load();
        let first_run = previous.is_none();
        let previous = previous.unwrap_or_default();
        let mut active = None;
        let mut referenced = HashSet::new();

        for (ix, entry) in previous.documents.iter().enumerate() {
            let recovery = entry.recovery.as_deref().and_then(|id| {
                referenced.insert(id.to_string());
                session::read_recovery(id).map(|recovery| (id.to_string(), recovery))
            });
            // Unsaved changes always come back; saved documents only when
            // the session is restored (just the active one without tabs).
            let wanted = settings.restore_session
                && paths.is_empty()
                && (settings.tabs || ix == previous.active);
            let doc = match recovery {
                Some((id, recovery)) => Some(self.restored_document(id, recovery, window, cx)),
                None if wanted => entry.path.as_ref().and_then(|path| {
                    let loaded = document::load(path).ok()?;
                    Some(cx.new(|cx| {
                        DocumentView::new_with_active(
                            loaded.text,
                            Some(path.clone()),
                            loaded.line_ending,
                            false,
                            window,
                            cx,
                        )
                    }))
                }),
                None => None,
            };
            if let Some(doc) = doc {
                let cursor = entry.cursor;
                doc.update(cx, |doc, cx| doc.set_cursor(cursor, window, cx));
                if ix == previous.active {
                    active = Some(self.documents.len());
                }
                self.add_document(doc, false, window, cx);
            }
        }

        let orphans = session::orphaned_recoveries(&referenced);
        let recovered = orphans.len()
            + self
                .documents
                .iter()
                .filter(|doc| doc.read(cx).is_dirty())
                .count();
        for (id, recovery) in orphans {
            let doc = self.restored_document(id, recovery, window, cx);
            self.add_document(doc, false, window, cx);
        }
        if recovered > 0 {
            let message = if recovered == 1 {
                tr!("notify.recovered_one").to_string()
            } else {
                tr!("notify.recovered_many", count = recovered).to_string()
            };
            // The window can show notifications once it has finished opening.
            window.defer(cx, move |window, cx| {
                window.push_notification(Notification::info(message), cx)
            });
        }

        if settings.restore_session {
            self.file_tree
                .update(cx, |tree, cx| tree.set_root(previous.folder.clone(), cx));
        }
        self.last_session = Some(previous);

        // Files being opened replace this untouched placeholder.
        if self.documents.is_empty() {
            let text = if first_run && paths.is_empty() {
                WELCOME.to_string()
            } else {
                String::new()
            };
            let doc = cx.new(|cx| {
                DocumentView::new_with_active(text, None, LineEnding::Lf, false, window, cx)
            });
            self.add_document(doc, false, window, cx);
        }
        self.active = active
            .unwrap_or(0)
            .min(self.documents.len().saturating_sub(1));
        let active_doc = self.active_document().clone();
        active_doc.update(cx, |doc, cx| doc.set_active(true, window, cx));
        if !paths.is_empty() {
            // Once the window is built: one may first ask about unsaved
            // changes, in a dialog that needs the window.
            cx.defer_in(window, |this, window, cx| {
                this.open_paths(paths, window, cx)
            });
        }
        self.focus_active(window, cx);
        self.sync_file_tree(cx);
    }

    fn restored_document(
        &mut self,
        id: String,
        recovery: session::Recovery,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<DocumentView> {
        cx.new(|cx| {
            let mut doc = DocumentView::new_with_active(
                String::new(),
                None,
                LineEnding::Lf,
                false,
                window,
                cx,
            );
            doc.restore_unsaved(id, recovery, window, cx);
            doc
        })
    }

    // ---------------------------------------------------------------------
    // Documents

    fn active_document(&self) -> &Entity<DocumentView> {
        &self.documents[self.active.min(self.documents.len() - 1)]
    }

    fn document_index(&self, id: EntityId) -> Option<usize> {
        self.documents.iter().position(|doc| doc.entity_id() == id)
    }

    fn shows_tabs(&self, cx: &App) -> bool {
        let settings = AppSettings::get(cx);
        !settings.focus_mode && (settings.tabs || self.detached || self.documents.len() > 1)
    }

    fn add_document(
        &mut self,
        doc: Entity<DocumentView>,
        activate: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.insert_document(doc, self.documents.len(), activate, window, cx);
    }

    fn insert_document(
        &mut self,
        doc: Entity<DocumentView>,
        index: usize,
        activate: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let subscriptions = vec![
            cx.observe(&doc, |_, _, cx| cx.notify()),
            cx.subscribe_in(&doc, window, |_, _, event, window, cx| match event {
                DocumentEvent::Notify(message) => {
                    window.push_notification(Notification::info(message.clone()), cx)
                }
            }),
        ];
        let prev_active = self.documents.get(self.active).cloned();
        self.document_subscriptions
            .push((doc.entity_id(), subscriptions));
        let index = index.min(self.documents.len());
        self.documents.insert(index, doc.clone());
        if activate {
            if let Some(prev) = prev_active
                && prev.entity_id() != doc.entity_id()
            {
                prev.update(cx, |doc, cx| doc.set_active(false, window, cx));
            }
            self.activate(index, window, cx);
        } else if self.documents.len() > 1 {
            doc.update(cx, |doc, cx| doc.set_active(false, window, cx));
            if index <= self.active {
                self.active += 1;
            }
        }
    }

    /// Remove `id` from this workspace while keeping the `DocumentView` entity
    /// alive for transfer to another window (no cache release, no recovery
    /// discard).
    fn take_document(
        &mut self,
        id: EntityId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<DocumentView>> {
        let ix = self.document_index(id)?;
        self.clear_tab_drag_state();
        let doc = self.documents.remove(ix);
        self.document_subscriptions
            .retain(|(subscribed, _)| *subscribed != id);
        if self.documents.is_empty() {
            if self.detached {
                self.closing = true;
                window.remove_window();
                return Some(doc);
            }
            let blank =
                cx.new(|cx| DocumentView::new(String::new(), None, LineEnding::Lf, window, cx));
            self.add_document(blank, false, window, cx);
        }
        if self.active > ix || self.active >= self.documents.len() {
            self.active = self.active.saturating_sub(1);
        }
        self.activate(self.active, window, cx);
        Some(doc)
    }

    fn reorder_tab(
        &mut self,
        doc_id: EntityId,
        target_id: EntityId,
        after: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.clear_tab_drag_state();
        let Some(from) = self.document_index(doc_id) else {
            return;
        };
        let Some(target) = self.document_index(target_id) else {
            return;
        };
        let to = compute_insert_index(self.documents.len(), from, target, after);
        if to == from {
            cx.notify();
            return;
        }
        let active_id = self.active_document().entity_id();
        let doc = self.documents.remove(from);
        self.documents.insert(to, doc);
        if let Some(new_active) = self.document_index(active_id) {
            self.active = new_active;
        }
        self.tab_scroll.scroll_to_item(to);
        self.save_session(window, cx);
        cx.notify();
    }

    fn move_tab_to_end(&mut self, doc_id: EntityId, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(last_id) = self.documents.last().map(|doc| doc.entity_id()) {
            self.reorder_tab(doc_id, last_id, true, window, cx);
        } else {
            self.clear_tab_drag_state();
        }
    }

    fn adopt_tab(
        &mut self,
        drag: &DraggedTab,
        target: Option<EntityId>,
        after: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.clear_tab_drag_state();
        if drag.source.entity_id() == cx.entity_id() {
            return;
        }
        let doc = drag
            .source_window
            .update(cx, |_, src_window, cx| {
                drag.source
                    .update(cx, |src, cx| src.take_document(drag.doc_id, src_window, cx))
                    .ok()
                    .flatten()
            })
            .ok()
            .flatten();
        let Some(doc) = doc else {
            return;
        };
        let insert_at = target
            .and_then(|id| self.document_index(id))
            .map(|ix| if after { ix + 1 } else { ix })
            .unwrap_or(self.documents.len())
            .min(self.documents.len());
        self.insert_document(doc, insert_at, true, window, cx);
    }

    fn detach_tab_to_window(
        &mut self,
        doc_id: EntityId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.clear_tab_drag_state();
        if self.documents.len() <= 1 {
            cx.notify();
            return;
        }
        let Some(doc) = self.take_document(doc_id, window, cx) else {
            return;
        };
        let bounds = match window.window_bounds() {
            WindowBounds::Windowed(bounds)
            | WindowBounds::Maximized(bounds)
            | WindowBounds::Fullscreen(bounds) => bounds,
        };
        let new_bounds = Bounds::new(
            point(bounds.origin.x + px(28.), bounds.origin.y + px(28.)),
            size(
                bounds.size.width.max(px(560.)),
                bounds.size.height.max(px(360.)),
            ),
        );
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(new_bounds)),
            window_min_size: Some(size(px(560.), px(360.))),
            kind: WindowKind::Normal,
            app_id: Some("dev.malgel.Malgel".into()),
            #[cfg(target_os = "linux")]
            window_background: gpui_kit::WindowBackgroundAppearance::Opaque,
            #[cfg(target_os = "linux")]
            window_decorations: Some(gpui_kit::WindowDecorations::Client),
            ..TitleBar::window_options()
        };
        let result = gpui_kit::open_window(options, cx, move |new_window, cx| {
            themes::apply(Some(new_window), cx);
            let app_menu_bar = crate::menus::init(cx);
            cx.new(|cx| Workspace::new_with_document(doc, app_menu_bar, new_window, cx))
        });
        if let Err(err) = result {
            eprintln!("malgel: could not open detached window: {err}");
        }
    }

    fn clear_tab_drag_state(&mut self) {
        self.tab_insert = None;
        self.dragging_tab_detach = false;
        self.merge_hover = false;
        self.cross_window_hover = None;
        self.pending_tab_drag = None;
    }

    fn clear_cross_window_hover(&mut self, cx: &mut App) {
        if let Some((handle, ws)) = self.cross_window_hover.take() {
            _ = handle.update(cx, |_, _, cx| {
                _ = ws.update(cx, |ws, cx| {
                    if ws.tab_insert.is_some() || ws.merge_hover {
                        ws.tab_insert = None;
                        ws.merge_hover = false;
                        cx.notify();
                    }
                });
            });
        }
    }

    fn find_merge_target(
        source_handle: AnyWindowHandle,
        screen_pos: Point<Pixels>,
        cx: &mut App,
    ) -> Option<(
        AnyWindowHandle,
        WeakEntity<Workspace>,
        Option<EntityId>,
        bool,
        bool,
    )> {
        let mut fallback = None;
        for (handle, target_ws) in live_other_workspaces(source_handle, cx) {
            let hit = handle
                .update(cx, |_, target_window, cx| {
                    let bounds = target_window.bounds();
                    if !bounds.contains(&screen_pos) {
                        return None;
                    }
                    let local_pos = point(
                        screen_pos.x - bounds.origin.x,
                        screen_pos.y - bounds.origin.y,
                    );
                    target_ws
                        .read_with(cx, |ws, _| {
                            let over_bar = ws
                                .tab_bar_bounds
                                .borrow()
                                .is_some_and(|bar| bar.contains(&local_pos));
                            let (target_tab, after) =
                                insert_target_for_local_pos(&ws.tab_bounds.borrow(), local_pos);
                            (target_tab, after, over_bar)
                        })
                        .ok()
                })
                .ok()
                .flatten();
            if let Some((target_tab, after, over_bar)) = hit {
                let candidate = (handle, target_ws, target_tab, after, over_bar);
                if over_bar {
                    return Some(candidate);
                }
                fallback = Some(candidate);
            }
        }
        fallback
    }

    fn update_cross_window_hover(
        &mut self,
        source_handle: AnyWindowHandle,
        screen_pos: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        let target = Self::find_merge_target(source_handle, screen_pos, cx);
        let next_handle = target.as_ref().map(|(h, _, _, _, _)| *h);
        if self.cross_window_hover.as_ref().map(|(h, _)| *h) != next_handle {
            self.clear_cross_window_hover(cx);
        }
        if let Some((target_handle, target_ws, target_tab, after, over_bar)) = target {
            self.cross_window_hover = Some((target_handle, target_ws.clone()));
            self.set_tab_drag_state(None, false, cx);
            _ = target_handle.update(cx, |_, _, cx| {
                _ = target_ws.update(cx, |ws, cx| {
                    let next_insert = if over_bar {
                        target_tab.map(|id| (id, after))
                    } else {
                        None
                    };
                    if ws.tab_insert != next_insert || !ws.merge_hover {
                        ws.tab_insert = next_insert;
                        ws.merge_hover = true;
                        cx.notify();
                    }
                });
            });
        }
    }

    fn try_merge_tab_into_other_window(
        &mut self,
        doc_id: EntityId,
        screen_pos: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.clear_cross_window_hover(cx);
        let Some((target_handle, target_ws, target_tab, after, _)) =
            Self::find_merge_target(window.window_handle(), screen_pos, cx)
        else {
            return false;
        };
        let Some(doc) = self.take_document(doc_id, window, cx) else {
            return false;
        };
        let inserted = target_handle.update(cx, |_, target_window, cx| {
            target_ws.update(cx, |target_ws, cx| {
                target_ws.clear_tab_drag_state();
                let insert_at = target_tab
                    .and_then(|id| target_ws.document_index(id))
                    .map(|ix| if after { ix + 1 } else { ix })
                    .unwrap_or(target_ws.documents.len())
                    .min(target_ws.documents.len());
                target_ws.insert_document(doc, insert_at, true, target_window, cx);
                target_window.activate_window();
            })
        });
        matches!(inserted, Ok(Ok(())))
    }

    fn set_tab_drag_state(
        &mut self,
        tab_insert: Option<(EntityId, bool)>,
        dragging_tab_detach: bool,
        cx: &mut Context<Self>,
    ) {
        if self.tab_insert != tab_insert || self.dragging_tab_detach != dragging_tab_detach {
            self.tab_insert = tab_insert;
            self.dragging_tab_detach = dragging_tab_detach;
            cx.notify();
        }
    }

    fn remove_document(&mut self, id: EntityId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = self.document_index(id) else {
            return;
        };
        let doc = self.documents.remove(ix);
        doc.update(cx, |doc, _| doc.discard_recovery());
        self.document_subscriptions
            .retain(|(subscribed, _)| *subscribed != id);
        doc.update(cx, |doc, cx| doc.release_caches(Some(&mut *window), cx));
        if self.documents.is_empty() {
            if self.detached {
                self.closing = true;
                window.remove_window();
                return;
            }
            let doc =
                cx.new(|cx| DocumentView::new(String::new(), None, LineEnding::Lf, window, cx));
            self.add_document(doc, false, window, cx);
        }
        if self.active > ix || self.active >= self.documents.len() {
            self.active = self.active.saturating_sub(1);
        }
        self.activate(self.active, window, cx);
    }

    /// Put `doc` in place of the active document.
    fn replace_active(
        &mut self,
        doc: Entity<DocumentView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let old = self.active_document().entity_id();
        let position = self.active;
        let subscriptions = vec![
            cx.observe(&doc, |_, _, cx| cx.notify()),
            cx.subscribe_in(&doc, window, |_, _, event, window, cx| match event {
                DocumentEvent::Notify(message) => {
                    window.push_notification(Notification::info(message.clone()), cx)
                }
            }),
        ];
        self.document_subscriptions
            .push((doc.entity_id(), subscriptions));
        self.documents.insert(position, doc);
        if let Some(ix) = self.document_index(old) {
            let removed = self.documents.remove(ix);
            removed.update(cx, |doc, _| doc.discard_recovery());
            self.document_subscriptions
                .retain(|(subscribed, _)| *subscribed != old);
            removed.update(cx, |doc, cx| doc.release_caches(Some(&mut *window), cx));
        }
        self.activate(position, window, cx);
    }

    fn activate(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.documents.is_empty() {
            return;
        }
        let next_ix = ix.min(self.documents.len() - 1);
        let prev = self.documents.get(self.active).cloned();
        let next = self.documents[next_ix].clone();
        self.active = next_ix;
        if let Some(prev) = prev
            && prev.entity_id() != next.entity_id()
        {
            prev.update(cx, |doc, cx| doc.set_active(false, window, cx));
        }
        next.update(cx, |doc, cx| doc.set_active(true, window, cx));
        self.tab_scroll.scroll_to_item(self.active);
        self.focus_active(window, cx);
        self.sync_file_tree(cx);
        self.save_session(window, cx);
        cx.notify();
    }

    fn activate_document(&mut self, id: EntityId, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(ix) = self.document_index(id) {
            self.activate(ix, window, cx);
        }
    }

    fn request_close_tab(&mut self, id: EntityId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = self.document_index(id) else {
            return;
        };
        let doc = self.documents[ix].clone();
        self.confirm_unsaved(doc, AfterConfirm::CloseDocument(id), window, cx);
    }

    fn has_live_focus(&self, window: &mut Window, cx: &mut App) -> bool {
        if self.focus_handle.contains_focused(window, cx) || GlobalState::is_in_deferred_context(cx)
        {
            return true;
        }
        if matches!(window.root::<gpui_kit::component::Root>(), Some(Some(_))) {
            return window.has_active_dialog(cx) || window.has_active_sheet(cx);
        }
        false
    }

    fn toggle_appearance_menu(
        &mut self,
        was_open: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if was_open {
            self._appearance_menu_sub = None;
            self.appearance_menu = None;
            cx.notify();
            return;
        }
        let appearance = AppSettings::get(cx).appearance;
        let previous_focus = if self.focus_handle.contains_focused(window, cx) {
            window.focused(cx)
        } else {
            Some(self.focus_handle.clone())
        };
        let menu = PopupMenu::build(window, cx, move |menu, _, _| {
            let menu = menu.when_some(previous_focus.clone(), |menu, ctx| menu.action_context(ctx));
            let menu = [Appearance::System, Appearance::Light, Appearance::Dark]
                .into_iter()
                .fold(menu, |menu, option| {
                    menu.item(
                        PopupMenuItem::new(appearance_label(option))
                            .checked(appearance == option)
                            .on_click(move |_, window, cx| {
                                window.dispatch_action(Box::new(SetAppearance(option)), cx);
                            }),
                    )
                });
            menu
        });
        let sub = cx.subscribe(&menu, move |this, _, _: &DismissEvent, cx| {
            this._appearance_menu_sub = None;
            this.appearance_menu = None;
            cx.notify();
        });
        menu.read(cx).focus_handle(cx).focus(window, cx);
        self._appearance_menu_sub = Some(sub);
        self.appearance_menu = Some(menu);
        cx.notify();
    }

    fn focus_active(&self, window: &mut Window, cx: &mut App) {
        let focus = self.active_document().read(cx).focus_target(cx);
        window.defer(cx, move |window, cx| focus.focus(window, cx));
    }

    fn sync_file_tree(&self, cx: &mut App) {
        let path = self.active_document().read(cx).path().cloned();
        let show_folder = AppSettings::get(cx).file_sidebar;
        self.file_tree.update(cx, |tree, cx| {
            // With no folder open, show the document's.
            if show_folder && tree.root().is_none() {
                tree.set_root(
                    path.as_deref()
                        .and_then(Path::parent)
                        .map(Path::to_path_buf),
                    cx,
                );
            }
            tree.set_active(path, cx)
        });
    }

    /// Open `paths`: as tabs when tabs are on, otherwise in place of the
    /// current document (asking about unsaved changes first).
    fn open_paths(&mut self, paths: Vec<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        self.open_paths_inner(paths, None, window, cx);
    }

    fn open_paths_inner(
        &mut self,
        paths: Vec<PathBuf>,
        confirmed_discard: Option<EntityId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tabs = AppSettings::get(cx).tabs;
        let last = paths.len().saturating_sub(1);
        for (ix, path) in paths.into_iter().enumerate() {
            let activate = !tabs || ix == last;
            let path = path.canonicalize().unwrap_or(path);
            if let Some(existing_ix) = self
                .documents
                .iter()
                .position(|doc| doc.read(cx).path() == Some(&path))
            {
                if activate {
                    self.activate(existing_ix, window, cx);
                }
                continue;
            }
            let active_doc = self.active_document();
            let active_id = active_doc.entity_id();
            let active_dirty = active_doc.read(cx).is_dirty();
            if !tabs && active_dirty && confirmed_discard != Some(active_id) {
                // One document at a time: settle this one first.
                self.confirm_unsaved(active_doc.clone(), AfterConfirm::OpenPath(path), window, cx);
                return;
            }
            self.load_path_inner(path, Placement::Default, None, activate, window, cx);
        }
    }

    /// Read `path` in the background and show it where `placement` says,
    /// scrolled to the heading `anchor` names, if any.
    fn load_path(
        &mut self,
        path: PathBuf,
        placement: Placement,
        anchor: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.load_path_inner(path, placement, anchor, true, window, cx);
    }

    fn load_path_inner(
        &mut self,
        path: PathBuf,
        placement: Placement,
        anchor: Option<String>,
        activate: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let path = path.canonicalize().unwrap_or(path);
        let (target_id, target_revision) = {
            let active = self.active_document();
            (active.entity_id(), active.read(cx).revision())
        };
        let read_path = path.clone();
        let task = cx
            .background_executor()
            .spawn(async move { document::load(&read_path) });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            _ = this.update_in(cx, |this, window, cx| match result {
                Ok(loaded) => {
                    let canonical = path.canonicalize().unwrap_or_else(|_| path.clone());
                    if let Some(ix) = this
                        .documents
                        .iter()
                        .position(|doc| doc.read(cx).path() == Some(&canonical))
                    {
                        if activate {
                            this.activate(ix, window, cx);
                        }
                        if let Some(anchor) = anchor {
                            let existing = this.documents[ix].clone();
                            this.reveal_anchor(&existing, &anchor, window, cx);
                        }
                        return;
                    }
                    AppSettings::update(cx, |settings| settings.push_recent(&canonical));
                    let (active_id, active_is_blank, active_revision) = {
                        let active = this.active_document();
                        let doc_ref = active.read(cx);
                        (active.entity_id(), doc_ref.is_blank(), doc_ref.revision())
                    };
                    let replace = should_replace_target(
                        placement,
                        AppSettings::get(cx).tabs,
                        active_id,
                        target_id,
                        active_is_blank,
                        active_revision,
                        target_revision,
                    );
                    let should_activate = replace || activate;
                    let doc = cx.new(|cx| {
                        DocumentView::new_with_active(
                            loaded.text,
                            Some(canonical),
                            loaded.line_ending,
                            should_activate,
                            window,
                            cx,
                        )
                    });
                    if replace {
                        this.replace_active(doc.clone(), window, cx);
                    } else {
                        this.add_document(doc.clone(), activate, window, cx);
                    }
                    if let Some(anchor) = anchor {
                        this.reveal_anchor(&doc, &anchor, window, cx);
                    }
                }
                Err(err) => {
                    AppSettings::update(cx, |settings| {
                        settings.recent_files.retain(|recent| recent != &path)
                    });
                    this.notify_error(
                        tr!("error.open", name = display_name(Some(&path)), error = err),
                        window,
                        cx,
                    );
                }
            });
        })
        .detach();
    }

    fn new_document(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let doc = cx.new(|cx| DocumentView::new(String::new(), None, LineEnding::Lf, window, cx));
        if AppSettings::get(cx).tabs {
            self.add_document(doc, true, window, cx);
        } else {
            self.replace_active(doc, window, cx);
        }
    }

    fn new_tab(&mut self, _: &NewTab, window: &mut Window, cx: &mut Context<Self>) {
        if AppSettings::get(cx).focus_mode {
            AppSettings::update(cx, |settings| settings.focus_mode = false);
        }
        let doc = cx.new(|cx| DocumentView::new(String::new(), None, LineEnding::Lf, window, cx));
        self.add_document(doc, true, window, cx);
    }

    fn notify_error(&self, message: impl Into<SharedString>, window: &mut Window, cx: &mut App) {
        window.push_notification(Notification::error(message), cx);
    }

    fn update_window_title(&mut self, window: &mut Window, cx: &App) {
        let doc = self.active_document().read(cx);
        let title = format!(
            "{}{} — Malgel",
            doc.name(),
            if doc.is_dirty() { " (edited)" } else { "" }
        );
        if title != self.window_title {
            window.set_window_title(&title);
            window.set_window_edited(self.documents.iter().any(|doc| doc.read(cx).is_dirty()));
            self.window_title = title;
        }
    }

    // ---------------------------------------------------------------------
    // Settings

    fn on_settings_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let settings = AppSettings::get(cx).clone();
        if settings.file_sidebar && self.file_tree.read(cx).root().is_none() {
            let dir = self.active_document().read(cx).dir();
            self.file_tree.update(cx, |tree, cx| tree.set_root(dir, cx));
            self.sync_file_tree(cx);
        }
        self.save_session(window, cx);
    }

    fn toggle(&mut self, update: impl FnOnce(&mut crate::settings::Settings), cx: &mut App) {
        AppSettings::update(cx, update);
    }

    // ---------------------------------------------------------------------
    // Session

    /// Remember the open documents, folder and window, when anything about
    /// them changed.
    fn save_session(&mut self, window: &mut Window, cx: &mut App) {
        if self.detached || (self.closing && self.last_session.is_none()) {
            return;
        }
        let documents = self
            .documents
            .iter()
            .filter_map(|doc| {
                let doc = doc.read(cx);
                let recovery = doc
                    .is_dirty()
                    .then(|| doc.recovery_id().map(str::to_string))
                    .flatten();
                (doc.path().is_some() || recovery.is_some()).then(|| SessionDocument {
                    path: doc.path().cloned(),
                    cursor: doc.cursor(cx),
                    recovery,
                })
            })
            .collect::<Vec<_>>();
        let active_id = self.active_document().entity_id();
        let active = self
            .documents
            .iter()
            .filter(|doc| {
                let doc = doc.read(cx);
                doc.path().is_some() || doc.recovery_id().is_some()
            })
            .position(|doc| doc.entity_id() == active_id)
            .unwrap_or(0);
        let (bounds, maximized) = match window.window_bounds() {
            WindowBounds::Windowed(bounds) => (bounds, false),
            WindowBounds::Maximized(bounds) | WindowBounds::Fullscreen(bounds) => (bounds, true),
        };
        let session = Session {
            documents,
            active,
            folder: self.file_tree.read(cx).root().map(Path::to_path_buf),
            window: Some(WindowPlacement {
                x: f32::from(bounds.origin.x),
                y: f32::from(bounds.origin.y),
                width: f32::from(bounds.size.width),
                height: f32::from(bounds.size.height),
                maximized,
            }),
        };
        if self.last_session.as_ref() != Some(&session) {
            session.save();
            self.last_session = Some(session);
        }
    }

    // ---------------------------------------------------------------------
    // Watching files

    /// Look for open files other programs changed, moved or deleted, and
    /// refresh the file sidebar.
    fn check_disk(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if AppSettings::get(cx).file_sidebar {
            self.file_tree.update(cx, |tree, cx| tree.refresh(cx));
        }
        // Save cursor positions and newly written recovery files.
        self.save_session(window, cx);

        let targets: Vec<(EntityId, PathBuf, Option<DiskStamp>, u64)> = self
            .documents
            .iter()
            .filter_map(|doc| {
                let id = doc.entity_id();
                let doc = doc.read(cx);
                let path = doc.path()?.clone();
                (!self.pending_disk_prompt.contains(&id))
                    .then(|| (id, path, doc.disk_stamp(), doc.saved_hash()))
            })
            .collect();
        if targets.is_empty() {
            return;
        }
        let task = cx.background_executor().spawn(async move {
            targets
                .into_iter()
                .filter_map(|(id, path, known, saved_hash)| {
                    let stamp = DiskStamp::of(&path);
                    if stamp == known {
                        return None;
                    }
                    let change = match stamp {
                        None if known.is_some() => DiskChange::Missing,
                        None => return None,
                        Some(_) => match document::load(&path) {
                            Ok(loaded) if content_hash(&loaded.text) == saved_hash => {
                                DiskChange::Touched(stamp)
                            }
                            Ok(loaded) => DiskChange::Changed {
                                text: loaded.text,
                                line_ending: loaded.line_ending,
                                stamp,
                            },
                            Err(_) => return None,
                        },
                    };
                    Some((id, change))
                })
                .collect::<Vec<_>>()
        });
        cx.spawn_in(window, async move |this, cx| {
            let changes = task.await;
            _ = this.update_in(cx, |this, window, cx| {
                for (id, change) in changes {
                    this.apply_disk_change(id, change, window, cx);
                }
            });
        })
        .detach();
    }

    fn apply_disk_change(
        &mut self,
        id: EntityId,
        change: DiskChange,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(doc) = self.document_index(id).map(|ix| self.documents[ix].clone()) else {
            return;
        };
        let name = doc.read(cx).name();
        match change {
            DiskChange::Touched(stamp) => doc.update(cx, |doc, _| doc.set_disk_stamp(stamp)),
            DiskChange::Missing => {
                doc.update(cx, |doc, cx| doc.mark_missing(cx));
                window
                    .push_notification(Notification::warning(tr!("disk.missing", name = name)), cx);
            }
            DiskChange::Changed {
                text,
                line_ending,
                stamp,
            } => {
                if !doc.read(cx).is_dirty() {
                    doc.update(cx, |doc, cx| doc.reload(text, line_ending, window, cx));
                    return;
                }
                if window.has_active_dialog(cx) {
                    // Ask once the current dialog is answered.
                    return;
                }
                doc.update(cx, |doc, _| doc.set_disk_stamp(stamp));
                self.pending_disk_prompt.insert(id);
                if let Some(ix) = self.document_index(id) {
                    self.activate(ix, window, cx);
                }
                let workspace = cx.weak_entity();
                let text = Arc::new(text);
                window.open_alert_dialog(cx, move |alert, _, _| {
                    let (keep, reload) = (workspace.clone(), workspace.clone());
                    let (reload_doc, text) = (doc.clone(), text.clone());
                    alert
                        .title(tr!("disk.changed_title", name = name))
                        .description(tr!("disk.changed_description"))
                        .footer(
                            DialogFooter::new()
                                .justify_end()
                                .child(
                                    Button::new("reload")
                                        .label(tr!("disk.use_disk"))
                                        .outline()
                                        .on_click(move |_, window, cx| {
                                            window.close_dialog(cx);
                                            let text = text.as_ref().clone();
                                            reload_doc.update(cx, |doc, cx| {
                                                doc.reload(text, line_ending, window, cx)
                                            });
                                            _ = reload.update(cx, |this, cx| {
                                                this.pending_disk_prompt.remove(&id);
                                                this.focus_active(window, cx);
                                            });
                                        }),
                                )
                                .child(
                                    Button::new("keep")
                                        .label(tr!("disk.keep_mine"))
                                        .primary()
                                        .on_click(move |_, window, cx| {
                                            window.close_dialog(cx);
                                            _ = keep.update(cx, |this, cx| {
                                                this.pending_disk_prompt.remove(&id);
                                                this.focus_active(window, cx);
                                            });
                                        }),
                                ),
                        )
                });
            }
        }
    }

    // ---------------------------------------------------------------------
    // File commands

    fn new_file(&mut self, _: &NewFile, window: &mut Window, cx: &mut Context<Self>) {
        if AppSettings::get(cx).tabs {
            self.new_document(window, cx);
        } else {
            self.confirm_unsaved(
                self.active_document().clone(),
                AfterConfirm::NewFile,
                window,
                cx,
            );
        }
    }

    fn open(&mut self, _: &Open, window: &mut Window, cx: &mut Context<Self>) {
        if AppSettings::get(cx).tabs {
            self.prompt_open(None, window, cx);
        } else {
            self.confirm_unsaved(
                self.active_document().clone(),
                AfterConfirm::OpenDialog(None),
                window,
                cx,
            );
        }
    }

    fn open_recent(&mut self, action: &OpenRecent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = AppSettings::get(cx).recent_files.get(action.0).cloned() else {
            return;
        };
        self.open_paths(vec![path], window, cx);
    }

    fn open_folder(&mut self, _: &OpenFolder, window: &mut Window, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(tr!("dialog.open_folder")),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths.await else {
                return;
            };
            let Some(folder) = paths.into_iter().next() else {
                return;
            };
            _ = this.update_in(cx, |this, window, cx| {
                this.file_tree
                    .update(cx, |tree, cx| tree.set_root(Some(folder), cx));
                this.sync_file_tree(cx);
                AppSettings::update(cx, |settings| settings.file_sidebar = true);
                this.save_session(window, cx);
            });
        })
        .detach();
    }

    fn close_document(&mut self, _: &CloseDocument, window: &mut Window, cx: &mut Context<Self>) {
        if !should_close_document_instead_of_window(AppSettings::get(cx).tabs, self.documents.len())
        {
            self.confirm_close(AfterConfirm::CloseWindow, window, cx);
            return;
        }
        let doc = self.active_document().clone();
        let id = doc.entity_id();
        self.confirm_unsaved(doc, AfterConfirm::CloseDocument(id), window, cx);
    }

    fn close_window(&mut self, _: &CloseWindow, window: &mut Window, cx: &mut Context<Self>) {
        self.confirm_close(AfterConfirm::CloseWindow, window, cx);
    }

    fn quit(&mut self, _: &Quit, window: &mut Window, cx: &mut Context<Self>) {
        self.confirm_close(AfterConfirm::Quit, window, cx);
    }

    /// Called by the platform before the window closes.
    fn request_close(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.closing {
            return true;
        }
        let unsaved = self
            .documents
            .iter()
            .any(|doc| doc.read(cx).is_dirty() && !self.discarded.contains(&doc.entity_id()));
        if unsaved {
            self.confirm_close(AfterConfirm::CloseWindow, window, cx);
            return false;
        }
        self.save_session(window, cx);
        self.closing = true;
        true
    }

    /// Close the window or quit once every document with unsaved changes
    /// has been saved or discarded, asking about each in turn.
    fn confirm_close(&mut self, next: AfterConfirm, window: &mut Window, cx: &mut Context<Self>) {
        let pending = self
            .documents
            .iter()
            .find(|doc| doc.read(cx).is_dirty() && !self.discarded.contains(&doc.entity_id()));
        match pending.cloned() {
            Some(doc) => {
                if let Some(ix) = self.document_index(doc.entity_id()) {
                    self.activate(ix, window, cx);
                }
                self.confirm_unsaved(doc, next, window, cx);
            }
            None => self.run_after_confirm(next, window, cx),
        }
    }

    /// Run `next` now, or once the user has saved or discarded `doc`'s
    /// changes.
    fn confirm_unsaved(
        &mut self,
        doc: Entity<DocumentView>,
        next: AfterConfirm,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !doc.read(cx).is_dirty() {
            self.run_after_confirm(next, window, cx);
            return;
        }
        if window.has_active_dialog(cx) {
            return;
        }

        let name = doc.read(cx).name();
        let workspace = cx.weak_entity();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let (save, discard, cancel) = (workspace.clone(), workspace.clone(), workspace.clone());
            let (save_next, discard_next) = (next.clone(), next.clone());
            let (save_doc, discard_doc) = (doc.clone(), doc.clone());
            alert
                .title(tr!("unsaved.title", name = name))
                .description(tr!("unsaved.description"))
                .footer(
                    DialogFooter::new()
                        .justify_end()
                        .child(
                            Button::new("discard")
                                .label(tr!("unsaved.dont_save"))
                                .outline()
                                .on_click(move |_, window, cx| {
                                    window.close_dialog(cx);
                                    let id = discard_doc.entity_id();
                                    let next = match discard_next.clone() {
                                        AfterConfirm::OpenDialog(_) => {
                                            AfterConfirm::OpenDialog(Some(id))
                                        }
                                        other => other,
                                    };
                                    let is_closing = matches!(
                                        next,
                                        AfterConfirm::CloseWindow | AfterConfirm::Quit
                                    );
                                    _ = discard.update(cx, |this, cx| {
                                        if is_closing {
                                            this.discarded.insert(id);
                                        }
                                        this.focus_active(window, cx);
                                        this.run_after_confirm(next, window, cx)
                                    });
                                }),
                        )
                        .child(div().flex_1())
                        .child(
                            Button::new("cancel")
                                .label(tr!("button.cancel"))
                                .outline()
                                .on_click(move |_, window, cx| {
                                    window.close_dialog(cx);
                                    _ = cancel.update(cx, |this, cx| {
                                        this.discarded.clear();
                                        this.focus_active(window, cx);
                                    });
                                }),
                        )
                        .child(
                            Button::new("save")
                                .label(tr!("button.save"))
                                .primary()
                                .on_click(move |_, window, cx| {
                                    window.close_dialog(cx);
                                    let next = save_next.clone();
                                    let doc = save_doc.clone();
                                    _ = save.update(cx, |this, cx| {
                                        this.focus_active(window, cx);
                                        this.save_document(doc, Some(next), window, cx)
                                    });
                                }),
                        ),
                )
        });
    }

    fn run_after_confirm(
        &mut self,
        next: AfterConfirm,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match next {
            AfterConfirm::NewFile => self.new_document(window, cx),
            AfterConfirm::OpenDialog(confirmed_discard) => {
                self.prompt_open(confirmed_discard, window, cx)
            }
            AfterConfirm::OpenPath(path) => {
                self.load_path(path, Placement::Default, None, window, cx)
            }
            AfterConfirm::ReplacePath(path) => {
                self.load_path(path, Placement::ReplaceActive, None, window, cx)
            }
            AfterConfirm::OpenLink(path, anchor) => {
                self.load_path(path, Placement::ReplaceActive, anchor, window, cx)
            }
            AfterConfirm::CloseDocument(id) => {
                self.discarded.remove(&id);
                self.remove_document(id, window, cx);
            }
            AfterConfirm::CloseWindow | AfterConfirm::Quit => {
                // More documents may still be waiting to be asked about.
                let pending = self.documents.iter().any(|doc| {
                    doc.read(cx).is_dirty() && !self.discarded.contains(&doc.entity_id())
                });
                if pending {
                    self.confirm_close(next, window, cx);
                    return;
                }
                for doc in &self.documents {
                    if self.discarded.contains(&doc.entity_id()) {
                        doc.update(cx, |doc, _| doc.discard_recovery());
                    }
                }
                self.save_session(window, cx);
                self.closing = true;
                if matches!(next, AfterConfirm::Quit) {
                    cx.quit();
                } else {
                    window.remove_window();
                }
            }
        }
    }

    // ---------------------------------------------------------------------
    // Files changed from the sidebar

    /// Documents (and recent files) in what moved follow it.
    fn files_moved(&mut self, from: &Path, to: &Path, window: &mut Window, cx: &mut Context<Self>) {
        for doc in self.documents.clone() {
            doc.update(cx, |doc, cx| {
                if let Some(path) = doc
                    .path()
                    .and_then(|path| file_tree::moved_path(path, from, to))
                {
                    doc.moved_to(path, cx);
                }
            });
        }
        AppSettings::update(cx, |settings| {
            for recent in &mut settings.recent_files {
                if let Some(path) = file_tree::moved_path(recent, from, to) {
                    *recent = path;
                }
            }
        });
        self.sync_file_tree(cx);
        self.save_session(window, cx);
        cx.notify();
    }

    /// Documents in what was deleted close, unless they have unsaved
    /// changes, which stay open to be saved elsewhere.
    fn files_deleted(&mut self, deleted: &Path, window: &mut Window, cx: &mut Context<Self>) {
        let closing: Vec<EntityId> = self
            .documents
            .iter()
            .filter(|doc| {
                let doc = doc.read(cx);
                !doc.is_dirty() && doc.path().is_some_and(|path| path.starts_with(deleted))
            })
            .map(|doc| doc.entity_id())
            .collect();
        for id in closing {
            self.remove_document(id, window, cx);
        }
        AppSettings::update(cx, |settings| {
            settings
                .recent_files
                .retain(|recent| !recent.starts_with(deleted))
        });
    }

    // ---------------------------------------------------------------------
    // Links

    /// Follow a link clicked in the active document's preview.
    fn follow_link(&mut self, action: &FollowLink, window: &mut Window, cx: &mut Context<Self>) {
        let doc = self.active_document().clone();
        let base_dir = doc.read(cx).dir();
        let Some(target) = links::classify(&action.url, base_dir.as_deref()) else {
            return;
        };
        match target {
            LinkTarget::Heading(anchor) => self.reveal_anchor(&doc, &anchor, window, cx),
            LinkTarget::External(url) => {
                if AppSettings::get(cx).confirm_web_links {
                    confirm_external_link(url, window, cx);
                } else {
                    cx.open_url(&url);
                }
            }
            LinkTarget::NeedsSavedDocument => {
                self.notify_error(tr!("links.save_first"), window, cx)
            }
            LinkTarget::File { path, anchor } => {
                if !path.exists() {
                    // Name the file as the link does, where it can.
                    let shown = base_dir
                        .as_deref()
                        .and_then(|dir| path.strip_prefix(dir).ok())
                        .unwrap_or(&path);
                    self.notify_error(tr!("links.not_found", name = shown.display()), window, cx);
                } else if path.is_file() && is_markdown_path(&path) {
                    let mut new_tab = AppSettings::get(cx).open_links_in == LinkPlacement::NewTab;
                    if action.alternate {
                        new_tab = !new_tab;
                    }
                    self.open_linked_document(path, anchor, new_tab, window, cx);
                } else {
                    confirm_open_file(path, window, cx);
                }
            }
        }
    }

    /// Show a diagram of the active document in a window of its own.
    fn view_diagram(&mut self, action: &ViewDiagram, _: &mut Window, cx: &mut Context<Self>) {
        let name = self.active_document().read(cx).name();
        diagram_viewer::open(
            &action.0,
            tr!("diagram.window_title", name = name).to_string(),
            cx,
        );
    }

    /// Show the Markdown file `path` (in a new tab, or in place of the
    /// active document), scrolled to `anchor`.
    fn open_linked_document(
        &mut self,
        path: PathBuf,
        anchor: Option<String>,
        new_tab: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let path = path.canonicalize().unwrap_or(path);
        if let Some(ix) = self
            .documents
            .iter()
            .position(|doc| doc.read(cx).path() == Some(&path))
        {
            self.activate(ix, window, cx);
            if let Some(anchor) = anchor {
                let doc = self.documents[ix].clone();
                self.reveal_anchor(&doc, &anchor, window, cx);
            }
            return;
        }
        if new_tab {
            self.load_path(path, Placement::NewTab, anchor, window, cx);
        } else {
            self.confirm_unsaved(
                self.active_document().clone(),
                AfterConfirm::OpenLink(path, anchor),
                window,
                cx,
            );
        }
    }

    /// Scroll `doc` to the heading `anchor` names, once it is laid out.
    fn reveal_anchor(
        &mut self,
        doc: &Entity<DocumentView>,
        anchor: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let doc = doc.clone();
        let anchor = anchor.to_string();
        window.defer(cx, move |window, cx| {
            doc.update(cx, |doc, cx| doc.reveal_anchor(&anchor, window, cx));
        });
    }

    fn prompt_open(
        &mut self,
        confirmed_discard: Option<EntityId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: AppSettings::get(cx).tabs,
            prompt: Some(tr!("dialog.open")),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths.await else {
                return;
            };
            _ = this.update_in(cx, |this, window, cx| {
                this.open_paths_inner(paths, confirmed_discard, window, cx);
            });
        })
        .detach();
    }

    fn save(&mut self, _: &Save, window: &mut Window, cx: &mut Context<Self>) {
        let doc = self.active_document().clone();
        self.save_document(doc, None, window, cx);
    }

    fn save_as(&mut self, _: &SaveAs, window: &mut Window, cx: &mut Context<Self>) {
        let doc = self.active_document().clone();
        self.prompt_save_path(doc, None, window, cx);
    }

    /// Save `doc`, asking for a location first when it has none, then
    /// continue with `next`.
    fn save_document(
        &mut self,
        doc: Entity<DocumentView>,
        next: Option<AfterConfirm>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match doc.read(cx).path().cloned() {
            Some(path) => {
                if self.write(&doc, &path, window, cx)
                    && let Some(next) = next
                {
                    self.run_after_confirm(next, window, cx);
                }
            }
            None => self.prompt_save_path(doc, next, window, cx),
        }
    }

    fn prompt_save_path(
        &mut self,
        doc: Entity<DocumentView>,
        next: Option<AfterConfirm>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (dir, name) = {
            let doc = doc.read(cx);
            let dir = default_dir(doc.dir());
            let name = match doc.path() {
                Some(_) => doc.name(),
                None => suggested_file_name(doc.analysis(), "md"),
            };
            (dir, name)
        };
        let chosen = cx.prompt_for_new_path(&dir, Some(&name));
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(path))) = chosen.await else {
                return;
            };
            _ = this.update_in(cx, |this, window, cx| {
                if this.write(&doc, &path, window, cx) {
                    AppSettings::update(cx, |settings| settings.push_recent(&path));
                    this.sync_file_tree(cx);
                    if let Some(next) = next {
                        this.run_after_confirm(next, window, cx);
                    }
                }
            });
        })
        .detach();
    }

    /// Write `doc` to `path`; reports failures to the user.
    fn write(
        &mut self,
        doc: &Entity<DocumentView>,
        path: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        match doc.update(cx, |doc, cx| doc.write_to(path, cx)) {
            Ok(()) => {
                self.save_session(window, cx);
                true
            }
            Err(err) => {
                self.notify_error(
                    tr!(
                        "error.save",
                        name = display_name(Some(&path.to_path_buf())),
                        error = err
                    ),
                    window,
                    cx,
                );
                false
            }
        }
    }

    fn export_html(&mut self, _: &ExportHtml, window: &mut Window, cx: &mut Context<Self>) {
        self.export(ExportFormat::Html, window, cx);
    }

    fn export_pdf(&mut self, _: &ExportPdf, window: &mut Window, cx: &mut Context<Self>) {
        self.export(ExportFormat::Pdf, window, cx);
    }

    fn export_docx(&mut self, _: &ExportDocx, window: &mut Window, cx: &mut Context<Self>) {
        self.export(ExportFormat::Docx, window, cx);
    }

    /// Ask where to save, then render and write the export in the
    /// background.
    fn export(&mut self, format: ExportFormat, window: &mut Window, cx: &mut Context<Self>) {
        let doc = self.active_document().read(cx);
        let dir = default_dir(doc.dir());
        let title = doc
            .analysis()
            .outline
            .first()
            .map(|heading| heading.text.clone())
            .unwrap_or_else(|| doc.name());
        let extension = format.extension();
        let name = match doc.path() {
            Some(path) => format!(
                "{}.{extension}",
                path.file_stem().unwrap_or_default().to_string_lossy()
            ),
            None => suggested_file_name(doc.analysis(), extension),
        };
        let source = doc.source().clone();
        let base_dir = doc.dir();
        let chosen = cx.prompt_for_new_path(&dir, Some(&name));
        cx.spawn_in(window, async move |_, cx| {
            let Ok(Ok(Some(path))) = chosen.await else {
                return;
            };
            let target = path.clone();
            let result = cx
                .background_executor()
                .spawn(async move {
                    let paper = Paper::from_locale();
                    let base_dir = base_dir.as_deref();
                    let bytes = match format {
                        ExportFormat::Html => Ok(export::to_html(&source, &title).into_bytes()),
                        ExportFormat::Pdf => pdf::to_pdf(&source, &title, base_dir, paper),
                        ExportFormat::Docx => docx::to_docx(&source, &title, base_dir, paper),
                    }?;
                    std::fs::write(&target, bytes).map_err(|err| err.to_string())
                })
                .await;
            _ = cx.update(|window, cx| {
                let name = display_name(Some(&path));
                let note = match result {
                    Ok(()) => Notification::success(tr!("export.done", name = name)),
                    Err(err) => Notification::error(tr!("export.failed", name = name, error = err)),
                };
                window.push_notification(note, cx);
            });
        })
        .detach();
    }

    /// Copy the selection, or the whole document, as formatted text.
    fn copy_rich_text(&mut self, _: &CopyRichText, window: &mut Window, cx: &mut Context<Self>) {
        let doc = self.active_document().read(cx);
        let editor = doc.editor().read(cx);
        let selection = editor.selected_range();
        let markdown = if selection.is_empty() || !AppSettings::get(cx).layout.shows_editor() {
            doc.source().to_string()
        } else {
            editor.value()[selection].to_string()
        };
        let base_dir = doc.dir();
        let task = cx.background_executor().spawn({
            let markdown = markdown.clone();
            async move { export::to_clipboard_html(&markdown, base_dir.as_deref()) }
        });
        cx.spawn_in(window, async move |_, cx| {
            let html = task.await;
            _ = cx.update(|window, cx| {
                let note = match rich_copy::copy_html(html, &markdown) {
                    Ok(()) => Notification::success(tr!("copy.rich_done")),
                    Err(err) => Notification::error(tr!("copy.failed", error = err)),
                };
                window.push_notification(note, cx);
            });
        })
        .detach();
    }

    fn reveal_in_folder(
        &mut self,
        _: &RevealInFolder,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.active_document().read(cx).path().cloned() {
            Some(path) => cx.reveal_path(&document::clean_reveal_path(&path)),
            None => window.push_notification(Notification::info(tr!("reveal.save_first")), cx),
        }
    }

    fn on_drop_paths(
        &mut self,
        paths: &ExternalPaths,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.clear_drop_state();
        let documents = markdown_paths(paths);
        if !documents.is_empty() {
            self.open_paths(documents, window, cx);
            return;
        }
        if AppSettings::get(cx).layout.shows_editor() || AppSettings::get(cx).focus_mode {
            let paths = paths.paths().to_vec();
            self.active_document()
                .clone()
                .update(cx, |doc, cx| doc.drop_images(&paths, window, cx));
            return;
        }
        self.notify_error(tr!("drop.not_markdown"), window, cx);
    }

    fn on_drop_paths_new_tab(
        &mut self,
        paths: &ExternalPaths,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.clear_drop_state();
        let documents = markdown_paths(paths);
        if documents.is_empty() {
            self.notify_error(tr!("drop.not_markdown"), window, cx);
            cx.stop_propagation();
            return;
        }
        let last = documents.len().saturating_sub(1);
        for (ix, path) in documents.into_iter().enumerate() {
            let activate = ix == last;
            let canonical = path.canonicalize().unwrap_or(path);
            if let Some(existing_ix) = self
                .documents
                .iter()
                .position(|doc| doc.read(cx).path() == Some(&canonical))
            {
                if activate {
                    self.activate(existing_ix, window, cx);
                }
                continue;
            }
            self.load_path_inner(canonical, Placement::NewTab, None, activate, window, cx);
        }
        cx.stop_propagation();
    }

    fn on_drop_paths_replace(
        &mut self,
        paths: &ExternalPaths,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.clear_drop_state();
        let documents = markdown_paths(paths);
        if documents.is_empty() {
            if AppSettings::get(cx).layout.shows_editor() || AppSettings::get(cx).focus_mode {
                let paths = paths.paths().to_vec();
                self.active_document()
                    .clone()
                    .update(cx, |doc, cx| doc.drop_images(&paths, window, cx));
                cx.stop_propagation();
                return;
            }
            self.notify_error(tr!("drop.not_markdown"), window, cx);
            cx.stop_propagation();
            return;
        }
        let last = documents.len().saturating_sub(1);
        let mut iter = documents.into_iter().enumerate();
        if let Some((ix, first)) = iter.next() {
            let activate = ix == last;
            let canonical = first.canonicalize().unwrap_or(first);
            if let Some(existing_ix) = self
                .documents
                .iter()
                .position(|doc| doc.read(cx).path() == Some(&canonical))
            {
                if activate {
                    self.activate(existing_ix, window, cx);
                }
            } else if self.active_document().read(cx).is_dirty() {
                self.confirm_unsaved(
                    self.active_document().clone(),
                    AfterConfirm::ReplacePath(canonical),
                    window,
                    cx,
                );
            } else {
                self.load_path_inner(canonical, Placement::ReplaceActive, None, true, window, cx);
            }
        }
        for (ix, path) in iter {
            let activate = ix == last;
            let canonical = path.canonicalize().unwrap_or(path);
            if let Some(existing_ix) = self
                .documents
                .iter()
                .position(|doc| doc.read(cx).path() == Some(&canonical))
            {
                if activate {
                    self.activate(existing_ix, window, cx);
                }
                continue;
            }
            self.load_path_inner(canonical, Placement::NewTab, None, activate, window, cx);
        }
        cx.stop_propagation();
    }

    fn clear_drop_state(&mut self) {
        self.dragging_markdown = false;
        self.drop_zone = None;
    }

    fn set_drop_state(
        &mut self,
        dragging_markdown: bool,
        zone: Option<DropZone>,
        cx: &mut Context<Self>,
    ) {
        if self.dragging_markdown != dragging_markdown || self.drop_zone != zone {
            self.dragging_markdown = dragging_markdown;
            self.drop_zone = zone;
            cx.notify();
        }
    }

    // ---------------------------------------------------------------------
    // View commands

    fn set_layout(&mut self, action: &SetLayout, window: &mut Window, cx: &mut Context<Self>) {
        let layout = action.0;
        AppSettings::update(cx, |settings| {
            settings.layout = layout;
            settings.focus_mode = false;
        });
        self.focus_active(window, cx);
    }

    fn toggle_focus_mode(
        &mut self,
        _: &ToggleFocusMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle(|settings| settings.focus_mode = !settings.focus_mode, cx);
        self.focus_active(window, cx);
    }

    fn go_to_heading(&mut self, _: &GoToHeading, window: &mut Window, cx: &mut Context<Self>) {
        if window.has_active_dialog(cx) {
            return;
        }
        self.headings
            .update(cx, |state, cx| state.set_query("", window, cx));
        let headings = self.headings.clone();
        let doc = self.active_document().clone();
        window.open_dialog(cx, move |dialog, window, cx| {
            let focus = headings.read(cx).focus_handle(cx);
            window.defer(cx, move |window, cx| focus.focus(window, cx));
            let outline = doc.read(cx).analysis().outline.clone();
            let items = outline.iter().map(|heading| {
                CommandItem::new()
                    .label(heading.text.clone())
                    .keywords([heading.text.clone()])
                    .icon(heading_icon(heading.level))
            });
            let confirm = doc.clone();
            dialog.close_button(false).p_0().child(
                Command::new(&headings)
                    .bordered(false)
                    .placeholder(tr!("heading.placeholder"))
                    .max_h(rems(24.))
                    .items(items)
                    .empty(|_, _, _| tr!("heading.none"))
                    .on_confirm(move |index: IndexPath, window, cx| {
                        window.close_dialog(cx);
                        confirm.update(cx, |doc, cx| doc.reveal_heading(index.row, window, cx));
                    })
                    .on_cancel(|window, cx| window.close_dialog(cx)),
            )
        });
    }

    fn zoom(&mut self, delta: f32, cx: &mut Context<Self>) {
        AppSettings::update(cx, |settings| {
            settings.font_size = if delta == 0. {
                crate::settings::DEFAULT_FONT_SIZE
            } else {
                clamp_font_size(settings.font_size + delta)
            };
        });
    }

    fn toggle_appearance(&mut self, _: &ToggleAppearance, _: &mut Window, cx: &mut Context<Self>) {
        let dark = cx.theme().is_dark();
        AppSettings::update(cx, |settings| {
            settings.appearance = if dark {
                Appearance::Light
            } else {
                Appearance::Dark
            };
        });
    }

    fn with_active(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        f: impl FnOnce(&mut DocumentView, &mut Window, &mut Context<DocumentView>),
    ) {
        let doc = self.active_document().clone();
        doc.update(cx, |doc, cx| f(doc, window, cx));
    }

    fn recheck_spelling(&mut self, cx: &mut Context<Self>) {
        for doc in self.documents.clone() {
            doc.update(cx, |doc, cx| doc.recheck_spelling(cx));
        }
    }

    fn open_settings(&mut self, _: &OpenSettings, window: &mut Window, cx: &mut Context<Self>) {
        open_settings(window, cx);
    }

    // ---------------------------------------------------------------------
    // Rendering

    fn render_title_bar(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let settings = AppSettings::get(cx);
        let layout = settings.layout;
        let appearance = settings.appearance;
        let focus_mode = settings.focus_mode;
        let is_dark = cx.theme().is_dark();
        let muted = cx.theme().muted_foreground;
        let show_menu_bar = !cfg!(target_os = "macos");
        let workspace = cx.weak_entity();
        let (doc_name, doc_dirty) = {
            let doc = self.active_document().read(cx);
            (doc.name(), doc.is_dirty())
        };
        let (appearance_icon, appearance_tooltip) = appearance_trigger(appearance, is_dark);

        // Constrain the inner row explicitly because `gpui-component`'s
        // `TitleBar` wraps its children in a container without `min_w_0()` or
        // `overflow_hidden()`, so long filenames otherwise push right-side
        // buttons and window controls off-screen.
        let bar_left_pad = if cfg!(target_os = "macos") {
            px(80.)
        } else {
            px(12.)
        };
        let controls_w = if cfg!(target_os = "macos") || cfg!(target_family = "wasm") {
            px(0.)
        } else {
            #[cfg(target_os = "linux")]
            let has_controls = matches!(
                window.window_decorations(),
                gpui_kit::Decorations::Client { .. }
            );
            #[cfg(not(target_os = "linux"))]
            let has_controls = true;
            if has_controls {
                let supported = window.window_controls();
                let count = 1 + usize::from(supported.minimize) + usize::from(supported.maximize);
                px(34.) * count as f32
            } else {
                px(0.)
            }
        };
        let bar_width = (window.viewport_size().width - bar_left_pad - controls_w).max(px(0.));
        // Size the menu bar tightly around the active locale's menu labels so
        // `.occlude()` never steals drag or double-click maximize from the
        // empty space to the right of the last menu item.
        let menus_width = if show_menu_bar {
            menu_bar_width(window, cx).min(bar_width)
        } else {
            px(0.)
        };

        let layout_button = |id: &'static str, icon: IconName, tooltip: SharedString, value| {
            Button::new(id)
                .icon(Icon::new(icon))
                .tooltip(tooltip)
                .selected(!focus_mode && layout == value)
        };

        TitleBar::new()
            .on_close_window(move |_, window, cx| {
                _ = workspace.update(cx, |this, cx| {
                    this.confirm_close(AfterConfirm::CloseWindow, window, cx)
                });
            })
            .child(
                h_flex()
                    .id("title-bar-row")
                    .h_full()
                    .w(bar_width)
                    .max_w(bar_width)
                    .min_w_0()
                    .overflow_hidden()
                    .when(show_menu_bar, |this| {
                        this.child(
                            h_flex()
                                .id("title-bar-menus")
                                .debug_selector(|| "title-bar-menus".to_string())
                                // Take clicks for menu items rather than the title
                                // bar's drag area behind them on Windows.
                                .occlude()
                                // Reclaim focus before `AppMenuBar` snapshots
                                // `action_context`, so scrolled-off Live editors
                                // cannot swallow View/File menu actions under `Root`.
                                .capture_any_mouse_down(cx.listener(|this, _, window, cx| {
                                    if !this.has_live_focus(window, cx) {
                                        this.focus_handle.focus(window, cx);
                                    }
                                }))
                                .h_full()
                                .w(menus_width)
                                .min_w_0()
                                .flex_shrink(1.0)
                                .overflow_hidden()
                                .child(self.app_menu_bar.clone())
                                .map_test_bounds("menus"),
                        )
                    })
                    .child(
                        // Bounded middle region keeps the title clear of menus and
                        // buttons while remaining draggable and double-click maximizable.
                        h_flex()
                            .id("title-bar-title")
                            .debug_selector(|| "title-bar-title".to_string())
                            .window_control_area(WindowControlArea::Drag)
                            .flex_1()
                            .min_w_0()
                            .px_2()
                            .overflow_hidden()
                            .justify_center()
                            .gap_1p5()
                            .text_sm()
                            .child(
                                div()
                                    .flex_shrink(1.0)
                                    .min_w_0()
                                    .font_weight(FontWeight::MEDIUM)
                                    .truncate()
                                    .child(doc_name),
                            )
                            .when(doc_dirty, |this| {
                                this.child(
                                    div()
                                        .flex_shrink_0()
                                        .whitespace_nowrap()
                                        .text_color(muted)
                                        .child(tr!("title.edited")),
                                )
                            })
                            .map_test_bounds("title"),
                    )
                    .child(
                        h_flex()
                            .id("title-bar-buttons")
                            .debug_selector(|| "title-bar-buttons".to_string())
                            // Take clicks for these buttons rather than the title
                            // bar's drag area behind them, which on Windows would
                            // treat them as clicks on the caption.
                            .occlude()
                            .flex_shrink_0()
                            .gap_2()
                            .pr_2()
                            .map_test_bounds("buttons")
                            .child(
                                ButtonGroup::new("layout")
                                    .ghost()
                                    .small()
                                    .compact()
                                    .child(layout_button(
                                        "layout-editor",
                                        IconName::PenLine,
                                        tr!("menu.editor"),
                                        Layout::Editor,
                                    ))
                                    .child(layout_button(
                                        "layout-split",
                                        IconName::Columns2,
                                        tr!("menu.editor_and_preview"),
                                        Layout::Split,
                                    ))
                                    .child(layout_button(
                                        "layout-preview",
                                        IconName::Eye,
                                        tr!("menu.preview"),
                                        Layout::Preview,
                                    ))
                                    .child(layout_button(
                                        "layout-live",
                                        IconName::SquarePen,
                                        tr!("menu.live_preview"),
                                        Layout::Live,
                                    ))
                                    .on_click(cx.listener(
                                        |_, clicked: &Vec<usize>, window, cx| {
                                            let layout = match clicked.first() {
                                                Some(0) => Layout::Editor,
                                                Some(2) => Layout::Preview,
                                                Some(3) => Layout::Live,
                                                _ => Layout::Split,
                                            };
                                            window.dispatch_action(Box::new(SetLayout(layout)), cx);
                                        },
                                    )),
                            )
                            .child({
                                let appearance_menu = self.appearance_menu.clone();
                                let appearance_open = appearance_menu.is_some();
                                let bounds_slot = self.appearance_menu_bounds.clone();
                                let trigger_bounds = bounds_slot.get();
                                div()
                                    .id("appearance-wrapper")
                                    .relative()
                                    .on_prepaint(move |bounds, _, _| {
                                        bounds_slot.set(bounds);
                                    })
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, _, window, cx| {
                                            window.prevent_default();
                                            cx.stop_propagation();
                                            this.toggle_appearance_menu(
                                                appearance_open,
                                                window,
                                                cx,
                                            );
                                        }),
                                    )
                                    .child(
                                        Button::new("appearance")
                                            .ghost()
                                            .small()
                                            .compact()
                                            .open(appearance_open)
                                            .icon(Icon::new(appearance_icon))
                                            .when(!appearance_open, |button| {
                                                button.tooltip(appearance_tooltip)
                                            }),
                                    )
                                    .when_some(appearance_menu, |this, menu| {
                                        this.child(deferred(
                                            anchored()
                                                .anchor(Anchor::TopRight)
                                                .position(point(
                                                    trigger_bounds.right(),
                                                    trigger_bounds.bottom() + px(4.),
                                                ))
                                                .snap_to_window_with_margin(px(8.))
                                                .child(div().occlude().child(menu)),
                                        ))
                                    })
                            }),
                    ),
            )
    }

    fn render_tabs(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (border, tab_bar, tab_active_bg, tab_active_fg, muted_fg, list_hover, list_active) = {
            let theme = cx.theme();
            (
                theme.border,
                theme.tab_bar,
                theme.tab_active,
                theme.tab_active_foreground,
                theme.muted_foreground,
                theme.list_hover,
                theme.list_active,
            )
        };
        let dragging_md = self.dragging_markdown;
        let over_new_tab = dragging_md && self.drop_zone == Some(DropZone::NewTab);
        let primary = cx.theme().primary;
        let primary_fg = cx.theme().primary_foreground;
        let drop_target = cx.theme().drop_target;
        let ws_tab_drag = cx.weak_entity();
        let source_window = window.window_handle();
        let tab_insert = self.tab_insert;
        let merge_hover = self.merge_hover;
        let last_tab_id = self.documents.last().map(|doc| doc.entity_id());
        self.tab_bounds.borrow_mut().clear();
        let tab_bar_bounds = Rc::clone(&self.tab_bar_bounds);
        h_flex()
            .id("tabs")
            .h(px(34.))
            .flex_none()
            .px_1()
            .gap_0p5()
            .border_b_1()
            .border_color(if over_new_tab || merge_hover {
                primary
            } else {
                border
            })
            .bg(if over_new_tab || merge_hover {
                primary.opacity(0.14)
            } else {
                tab_bar
            })
            .on_prepaint(move |bounds, _, _| {
                *tab_bar_bounds.borrow_mut() = Some(bounds);
            })
            .on_drag_move::<DraggedTab>(cx.listener(
                move |this, event: &DragMoveEvent<DraggedTab>, _, cx| {
                    let drag = event.drag(cx);
                    let can_detach =
                        drag.source.entity_id() != cx.entity_id() || this.documents.len() > 1;
                    if !event.bounds.contains(&event.event.position) {
                        this.set_tab_drag_state(None, can_detach, cx);
                    } else if this.dragging_tab_detach {
                        this.set_tab_drag_state(this.tab_insert, false, cx);
                    }
                },
            ))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    if event.click_count == 2 {
                        this.new_tab(&NewTab, window, cx);
                    }
                }),
            )
            .on_drop(cx.listener(Self::on_drop_paths_new_tab))
            .drag_over::<ExternalPaths>(move |style, paths, _, cx| {
                let has_md = has_markdown_paths(paths);
                if has_md {
                    let ws = ws_tab_drag.clone();
                    cx.defer(move |cx| {
                        _ = ws.update(cx, |this, cx| {
                            this.set_drop_state(true, Some(DropZone::NewTab), cx)
                        });
                    });
                    style.bg(drop_target).border_b_2().border_color(primary)
                } else {
                    style
                }
            })
            .child(
                h_flex()
                    .id("tabs-scroll")
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .items_center()
                    .gap_0p5()
                    .overflow_x_scroll()
                    .track_scroll(&self.tab_scroll)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, event: &MouseDownEvent, window, cx| {
                            if event.click_count == 2 {
                                cx.stop_propagation();
                                this.new_tab(&NewTab, window, cx);
                            }
                        }),
                    )
                    .on_drop::<DraggedTab>(cx.listener(|this, drag: &DraggedTab, window, cx| {
                        if drag.source.entity_id() == cx.entity_id() {
                            this.move_tab_to_end(drag.doc_id, window, cx);
                        } else {
                            this.adopt_tab(drag, None, true, window, cx);
                        }
                    }))
                    .children(self.documents.iter().enumerate().map(|(ix, doc)| {
                        let id = doc.entity_id();
                        let (name, dirty, path) = {
                            let doc_ref = doc.read(cx);
                            (
                                SharedString::from(doc_ref.name()),
                                doc_ref.is_dirty(),
                                doc_ref.path().cloned(),
                            )
                        };
                        let active = ix == self.active;
                        let insert_before = tab_insert == Some((id, false));
                        let insert_after = tab_insert == Some((id, true));
                        let tooltip_path = path
                            .as_ref()
                            .map(|p| SharedString::from(p.display().to_string()));
                        let reveal = reveal_label();
                        let workspace = cx.weak_entity();
                        let drag_payload = DraggedTab {
                            source: workspace.clone(),
                            source_window,
                            doc_id: id,
                            name: name.clone(),
                        };
                        let tab_bounds = Rc::clone(&self.tab_bounds);
                        h_flex()
                            .id(("tab", id.as_u64()))
                            .group("tab")
                            .relative()
                            .h(px(28.))
                            .max_w(px(220.))
                            .flex_none()
                            .pl_3()
                            .pr_1()
                            .gap_1()
                            .rounded_md()
                            .text_sm()
                            .cursor_pointer()
                            .on_prepaint(move |bounds, _, _| {
                                let mut list = tab_bounds.borrow_mut();
                                if let Some(entry) = list.iter_mut().find(|(tid, _)| *tid == id) {
                                    entry.1 = bounds;
                                } else {
                                    list.push((id, bounds));
                                }
                            })
                            .when(active, |this| {
                                this.bg(tab_active_bg)
                                    .text_color(tab_active_fg)
                                    .font_weight(FontWeight::MEDIUM)
                            })
                            .when(!active, |this| {
                                this.text_color(muted_fg)
                                    .hover(move |style| style.bg(list_hover))
                            })
                            .when(insert_before, |this| {
                                this.child(
                                    div()
                                        .absolute()
                                        .left_0()
                                        .top(px(4.))
                                        .bottom(px(4.))
                                        .w(px(2.))
                                        .rounded_full()
                                        .bg(primary),
                                )
                            })
                            .when(insert_after, |this| {
                                this.child(
                                    div()
                                        .absolute()
                                        .right_0()
                                        .top(px(4.))
                                        .bottom(px(4.))
                                        .w(px(2.))
                                        .rounded_full()
                                        .bg(primary),
                                )
                            })
                            .when_some(tooltip_path, |this, path| {
                                this.tooltip(move |window, cx| {
                                    Tooltip::new(path.clone()).build(window, cx)
                                })
                            })
                            .on_drag(drag_payload, |drag, _, _, cx| {
                                cx.new(|_| DraggedTabPreview {
                                    name: drag.name.clone(),
                                })
                            })
                            .on_drag_move::<DraggedTab>(cx.listener(
                                move |this, event: &DragMoveEvent<DraggedTab>, _, cx| {
                                    if event.bounds.contains(&event.event.position) {
                                        let after =
                                            event.event.position.x >= event.bounds.center().x;
                                        this.set_tab_drag_state(Some((id, after)), false, cx);
                                    }
                                },
                            ))
                            .on_drop::<DraggedTab>(cx.listener(
                                move |this, drag: &DraggedTab, window, cx| {
                                    let after =
                                        this.tab_insert.is_some_and(|(tid, a)| tid == id && a);
                                    if drag.source.entity_id() == cx.entity_id() {
                                        this.reorder_tab(drag.doc_id, id, after, window, cx);
                                    } else {
                                        this.adopt_tab(drag, Some(id), after, window, cx);
                                    }
                                },
                            ))
                            .child(div().truncate().child(name))
                            .child(
                                div()
                                    .id(("tab-close", id.as_u64()))
                                    .size(px(18.))
                                    .flex_none()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded_sm()
                                    .hover(move |style| style.bg(list_active))
                                    .child(div().when(dirty, |this| {
                                        this.child(div().size(px(7.)).rounded_full().bg(muted_fg))
                                            .group_hover("tab", |style| style.invisible())
                                    }))
                                    .child(
                                        div()
                                            .absolute()
                                            .invisible()
                                            .when(active && !dirty, |this| this.visible())
                                            .group_hover("tab", |style| style.visible())
                                            .child(Icon::new(IconName::Close).xsmall()),
                                    )
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, _, window, cx| {
                                            cx.stop_propagation();
                                            this.request_close_tab(id, window, cx);
                                        }),
                                    ),
                            )
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                                    if event.click_count == 2 {
                                        cx.stop_propagation();
                                        this.request_close_tab(id, window, cx);
                                    } else {
                                        this.activate_document(id, window, cx);
                                    }
                                }),
                            )
                            .on_mouse_down(
                                MouseButton::Middle,
                                cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.request_close_tab(id, window, cx);
                                }),
                            )
                            .context_menu(move |menu, _, _| {
                                let close_workspace = workspace.clone();
                                let reveal_path = path.clone();
                                let has_path = reveal_path.is_some();
                                menu.item(PopupMenuItem::new(tr!("tabs.close")).on_click(
                                    move |_, window, cx| {
                                        _ = close_workspace.update(cx, |this, cx| {
                                            this.request_close_tab(id, window, cx);
                                        });
                                    },
                                ))
                                .item(
                                    PopupMenuItem::new(reveal.clone())
                                        .disabled(!has_path)
                                        .on_click(move |_, _, cx| {
                                            if let Some(path) = &reveal_path {
                                                cx.reveal_path(&document::clean_reveal_path(path));
                                            }
                                        }),
                                )
                            })
                    }))
                    .child(
                        div()
                            .id("tabs-drop-tail")
                            .flex_1()
                            .min_w(px(8.))
                            .h_full()
                            .on_drag_move::<DraggedTab>(cx.listener(
                                move |this, event: &DragMoveEvent<DraggedTab>, _, cx| {
                                    if event.bounds.contains(&event.event.position) {
                                        this.set_tab_drag_state(
                                            last_tab_id.map(|id| (id, true)),
                                            false,
                                            cx,
                                        );
                                    }
                                },
                            ))
                            .on_drop::<DraggedTab>(cx.listener(
                                |this, drag: &DraggedTab, window, cx| {
                                    if drag.source.entity_id() == cx.entity_id() {
                                        this.move_tab_to_end(drag.doc_id, window, cx);
                                    } else {
                                        this.adopt_tab(drag, None, true, window, cx);
                                    }
                                },
                            )),
                    ),
            )
            .when(dragging_md, |this| {
                this.child(
                    div()
                        .flex_none()
                        .px_2()
                        .py_0p5()
                        .rounded_sm()
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .bg(if over_new_tab {
                            primary
                        } else {
                            primary.opacity(0.18)
                        })
                        .text_color(if over_new_tab { primary_fg } else { primary })
                        .child(tr!("drop.new_tab")),
                )
            })
            .child(
                Button::new("new-tab")
                    .flex_none()
                    .ghost()
                    .xsmall()
                    .icon(Icon::new(IconName::Plus))
                    .tooltip(tr!("tabs.new"))
                    .on_click(|_, window, cx| window.dispatch_action(Box::new(NewTab), cx)),
            )
    }

    fn render_outline(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let doc = self.active_document().read(cx);
        let analysis = Arc::clone(doc.analysis());
        let count = analysis.outline.len();
        let current = doc.current_heading(cx);
        let min_level = analysis
            .outline
            .iter()
            .map(|heading| heading.level)
            .min()
            .unwrap_or(1);
        let (sidebar_bg, active_bg, foreground, muted, hover) = (
            theme.sidebar,
            theme.list_active,
            theme.foreground,
            theme.muted_foreground,
            theme.list_hover,
        );

        let body = if count == 0 {
            div()
                .id("outline-body")
                .flex_1()
                .min_h_0()
                .px_1()
                .pb_2()
                .child(
                    div()
                        .p_3()
                        .text_sm()
                        .text_color(muted)
                        .child(tr!("outline.empty")),
                )
                .into_any_element()
        } else {
            div()
                .id("outline-body")
                .flex_1()
                .min_h_0()
                .px_1()
                .pb_2()
                .child(
                    uniform_list(
                        "outline",
                        count,
                        cx.processor(move |_, range: Range<usize>, _, cx| {
                            range
                                .filter_map(|ix| {
                                    let heading = analysis.outline.get(ix)?;
                                    let active = Some(ix) == current;
                                    let indent = px(10.
                                        + 12. * f32::from(heading.level.saturating_sub(min_level)));
                                    Some(
                                        div()
                                            .id(("heading", ix))
                                            .w_full()
                                            .flex_none()
                                            .py_1()
                                            .pr_2()
                                            .pl(indent)
                                            .rounded_md()
                                            .text_sm()
                                            .truncate()
                                            .cursor_pointer()
                                            .when(heading.level <= min_level, |this| {
                                                this.font_weight(FontWeight::MEDIUM)
                                            })
                                            .when(active, |this| {
                                                this.bg(active_bg).text_color(foreground)
                                            })
                                            .when(!active, |this| {
                                                this.text_color(muted)
                                                    .hover(move |style| style.bg(hover))
                                            })
                                            .child(heading.text.clone())
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.with_active(window, cx, |doc, window, cx| {
                                                    doc.reveal_heading(ix, window, cx)
                                                });
                                            }))
                                            .into_any_element(),
                                    )
                                })
                                .collect::<Vec<gpui_kit::AnyElement>>()
                        }),
                    )
                    .size_full()
                    .track_scroll(&self.outline_scroll),
                )
                .vertical_scrollbar(&self.outline_scroll)
                .into_any_element()
        };

        v_flex()
            .size_full()
            .bg(sidebar_bg)
            .child(
                div()
                    .h(px(32.))
                    .flex_none()
                    .flex()
                    .items_center()
                    .px_3()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(muted)
                    .child("OUTLINE"),
            )
            .child(body)
    }

    fn render_status_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let doc = self.active_document().read(cx);
        let stats = doc.analysis().stats;
        let editor = doc.editor().read(cx);
        let position = editor.cursor_position();
        let selection = editor.selected_range();
        let line_ending = doc.line_ending();
        let settings = AppSettings::get(cx);
        let muted = cx.theme().muted_foreground;
        let item = |text: String| div().text_color(muted).child(text);

        StatusBar::new()
            .left(
                h_flex()
                    .gap_4()
                    .child(item(if stats.words == 1 {
                        tr!("status.words_one", count = 1).to_string()
                    } else {
                        tr!("status.words_other", count = group_thousands(stats.words)).to_string()
                    }))
                    .child(item(if stats.characters == 1 {
                        tr!("status.chars_one", count = 1).to_string()
                    } else {
                        tr!(
                            "status.chars_other",
                            count = group_thousands(stats.characters)
                        )
                        .to_string()
                    }))
                    .when(stats.words > 0, |this| {
                        this.child(item(
                            tr!("status.read", count = stats.reading_minutes()).to_string(),
                        ))
                    }),
            )
            .right(
                h_flex()
                    .gap_4()
                    .when(settings.layout.shows_editor(), |this| {
                        this.child(item(if selection.is_empty() {
                            tr!(
                                "status.position",
                                line = position.line + 1,
                                column = position.character + 1
                            )
                            .to_string()
                        } else {
                            tr!(
                                "status.position_selected",
                                line = position.line + 1,
                                column = position.character + 1,
                                count = group_thousands(selection.len())
                            )
                            .to_string()
                        }))
                    })
                    .when(settings.spell_check, |this| {
                        this.child(item(
                            settings
                                .spell_language
                                .clone()
                                .unwrap_or_else(spell::default_language)
                                .replace('_', "-"),
                        ))
                    })
                    .child(item(line_ending.label().to_string()))
                    .child(item("Markdown".to_string())),
            )
    }
}

/// The settings dialog: Malgel's optional features and how it behaves.
pub fn open_settings(window: &mut Window, cx: &mut App) {
    if window.has_active_dialog(cx) {
        return;
    }
    // Ask the system afresh each time, as the user may have changed the
    // default app elsewhere.
    default_app::refresh(cx);
    window.open_dialog(cx, |dialog, _, cx| {
        let settings = AppSettings::get(cx).clone();
        let default_status = default_app::status(cx);
        let row = |id: &'static str,
                   title: SharedString,
                   description: SharedString,
                   checked: bool,
                   update: fn(&mut crate::settings::Settings, bool),
                   cx: &App| {
            h_flex()
                .gap_4()
                .py_2()
                .justify_between()
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_0p5()
                        .child(div().text_sm().font_weight(FontWeight::MEDIUM).child(title))
                        .child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(description),
                        ),
                )
                .child(
                    Switch::new(id)
                        .checked(checked)
                        .on_click(move |checked, _, cx| {
                            let checked = *checked;
                            AppSettings::update(cx, |settings| update(settings, checked));
                        }),
                )
        };
        let section = |title: SharedString| {
            div()
                .pt_3()
                .text_xs()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(cx.theme().muted_foreground)
                .child(title)
        };
        dialog.title(tr!("settings.title")).w(px(580.)).child(
            v_flex()
                .max_h(px(580.))
                .pr_2()
                .overflow_y_scrollbar()
                .child(section(tr!("settings.section.workspace")))
                .child(language_row(settings.language.clone(), cx))
                .child(appearance_row(settings.appearance, cx))
                .child(row(
                    "tabs",
                    tr!("settings.tabs.title"),
                    tr!("settings.tabs.description"),
                    settings.tabs,
                    |settings, on| settings.tabs = on,
                    cx,
                ))
                .child(row(
                    "file-sidebar",
                    tr!("settings.sidebar.title"),
                    tr!("settings.sidebar.description"),
                    settings.file_sidebar,
                    |settings, on| settings.file_sidebar = on,
                    cx,
                ))
                .child(row(
                    "outline",
                    tr!("settings.outline.title"),
                    tr!("settings.outline.description"),
                    settings.outline_sidebar,
                    |settings, on| settings.outline_sidebar = on,
                    cx,
                ))
                .child(row(
                    "restore-session",
                    tr!("settings.restore.title"),
                    tr!("settings.restore.description"),
                    settings.restore_session,
                    |settings, on| settings.restore_session = on,
                    cx,
                ))
                .child(section(tr!("settings.section.writing")))
                .child(row(
                    "spell-check",
                    tr!("settings.spell.title"),
                    tr!("settings.spell.description"),
                    settings.spell_check,
                    |settings, on| settings.spell_check = on,
                    cx,
                ))
                .child(row(
                    "scroll-sync",
                    tr!("settings.sync.title"),
                    tr!("settings.sync.description"),
                    settings.scroll_sync,
                    |settings, on| settings.scroll_sync = on,
                    cx,
                ))
                .child(row(
                    "soft-wrap",
                    tr!("settings.wrap.title"),
                    tr!("settings.wrap.description"),
                    settings.soft_wrap,
                    |settings, on| settings.soft_wrap = on,
                    cx,
                ))
                .child(row(
                    "line-numbers",
                    tr!("settings.numbers.title"),
                    tr!("settings.numbers.description"),
                    settings.line_numbers,
                    |settings, on| settings.line_numbers = on,
                    cx,
                ))
                .child(
                    h_flex()
                        .gap_4()
                        .py_2()
                        .justify_between()
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_0p5()
                                .child(
                                    div()
                                        .text_sm()
                                        .font_weight(FontWeight::MEDIUM)
                                        .child(tr!("settings.math.overflow_title")),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(tr!("settings.math.overflow_description")),
                                ),
                        )
                        .child(
                            RadioGroup::horizontal("math-overflow")
                                .flex_none()
                                .child(tr!("settings.math.overflow_scale"))
                                .child(tr!("settings.math.overflow_scroll"))
                                .selected_index(Some(match settings.math_overflow {
                                    MathOverflow::Scale => 0,
                                    MathOverflow::Scroll => 1,
                                }))
                                .on_click(|ix, _, cx| {
                                    let mode = if *ix == 0 {
                                        MathOverflow::Scale
                                    } else {
                                        MathOverflow::Scroll
                                    };
                                    AppSettings::update(cx, |settings| {
                                        settings.math_overflow = mode
                                    });
                                }),
                        ),
                )
                .child(section(tr!("settings.section.syntax")))
                .child(syntax_colors_section(&settings.syntax_colors, cx))
                .child(section(tr!("settings.section.links")))
                .child(
                    h_flex()
                        .gap_4()
                        .py_2()
                        .justify_between()
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_0p5()
                                .child(
                                    div()
                                        .text_sm()
                                        .font_weight(FontWeight::MEDIUM)
                                        .child(tr!("settings.links.open_in")),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(if cfg!(target_os = "macos") {
                                            tr!("settings.links.mac_hint")
                                        } else {
                                            tr!("settings.links.hint")
                                        }),
                                ),
                        )
                        .child(
                            RadioGroup::horizontal("open-links-in")
                                .flex_none()
                                .child(tr!("settings.links.new_tab"))
                                .child(tr!("settings.links.same_tab"))
                                .selected_index(Some(match settings.open_links_in {
                                    LinkPlacement::NewTab => 0,
                                    LinkPlacement::SameTab => 1,
                                }))
                                .on_click(|ix, _, cx| {
                                    let placement = if *ix == 0 {
                                        LinkPlacement::NewTab
                                    } else {
                                        LinkPlacement::SameTab
                                    };
                                    AppSettings::update(cx, |settings| {
                                        settings.open_links_in = placement
                                    });
                                }),
                        ),
                )
                .child(row(
                    "confirm-web-links",
                    tr!("settings.links.confirm_title"),
                    tr!("settings.links.confirm_description"),
                    settings.confirm_web_links,
                    |settings, on| settings.confirm_web_links = on,
                    cx,
                ))
                .child(section(tr!("settings.section.files")))
                .child(default_app_row(default_status, cx))
                .child(section(tr!("settings.section.updates")))
                .child(row(
                    "check-for-updates",
                    tr!("settings.updates.title"),
                    tr!("settings.updates.description"),
                    settings.check_for_updates,
                    |settings, on| settings.check_for_updates = on,
                    cx,
                )),
        )
    });
}

/// The settings section for toggling and customizing Markdown syntax colors.
fn syntax_colors_section(colors: &crate::settings::SyntaxColors, cx: &App) -> impl IntoElement {
    const PALETTE: &[(&str, &str)] = &[
        ("Orange Red", "#C2410C"),
        ("Amber", "#B45309"),
        ("Gold", "#CA8A04"),
        ("Green", "#15803D"),
        ("Emerald", "#059669"),
        ("Teal", "#0F766E"),
        ("Cyan", "#0E7490"),
        ("Sky Blue", "#0284C7"),
        ("Blue", "#1D4ED8"),
        ("Indigo", "#4338CA"),
        ("Violet", "#6D28D9"),
        ("Purple", "#7C3AED"),
        ("Rose", "#BE123C"),
        ("Slate", "#475569"),
    ];
    let color_picker = |id: &'static str,
                        label: SharedString,
                        current_hex: String,
                        set: fn(&mut crate::settings::SyntaxColors, String),
                        cx: &App| {
        let parsed = crate::settings::parse_hex_color(&current_hex).unwrap_or(0x64748B);
        let swatch = gpui_kit::Hsla::from(rgb(parsed));
        let label_for_dialog = label.clone();
        let current_for_dialog = current_hex.clone();
        let current_for_menu = current_hex.clone();
        h_flex()
            .flex_1()
            .min_w_0()
            .gap_2()
            .py_1()
            .px_2()
            .rounded_md()
            .border_1()
            .border_color(cx.theme().border)
            .justify_between()
            .child(
                h_flex()
                    .min_w_0()
                    .gap_2()
                    .child(
                        div()
                            .flex_none()
                            .size(px(12.))
                            .rounded_full()
                            .bg(swatch)
                            .border_1()
                            .border_color(cx.theme().border),
                    )
                    .child(div().text_xs().truncate().child(label)),
            )
            .child(
                Button::new(id)
                    .label(SharedString::from(current_hex.clone()))
                    .xsmall()
                    .outline()
                    .dropdown_caret(true)
                    .dropdown_menu(move |menu, _, _| {
                        let mut menu = menu;
                        for (name, hex) in PALETTE {
                            let hex_owned = (*hex).to_string();
                            let checked = current_for_menu.eq_ignore_ascii_case(hex);
                            menu = menu.item(
                                PopupMenuItem::new(format!("{name}  {hex}"))
                                    .checked(checked)
                                    .on_click(move |_, _, cx| {
                                        let value = hex_owned.clone();
                                        AppSettings::update(cx, |settings| {
                                            set(&mut settings.syntax_colors, value);
                                        });
                                    }),
                            );
                        }
                        let label_clone = label_for_dialog.clone();
                        let initial_hex = current_for_dialog.clone();
                        menu.separator().item(
                            PopupMenuItem::new(tr!("settings.syntax.custom")).on_click(
                                move |_, window, cx| {
                                    open_custom_color_dialog(
                                        label_clone.clone(),
                                        initial_hex.clone(),
                                        set,
                                        window,
                                        cx,
                                    );
                                },
                            ),
                        )
                    }),
            )
    };

    let items: [(
        &'static str,
        SharedString,
        String,
        fn(&mut crate::settings::SyntaxColors, String),
    ); 12] = [
        (
            "syntax-h1",
            tr!("settings.syntax.h1"),
            colors.h1.clone(),
            |c, v| c.h1 = v,
        ),
        (
            "syntax-h2",
            tr!("settings.syntax.h2"),
            colors.h2.clone(),
            |c, v| c.h2 = v,
        ),
        (
            "syntax-h3",
            tr!("settings.syntax.h3"),
            colors.h3.clone(),
            |c, v| c.h3 = v,
        ),
        (
            "syntax-h4",
            tr!("settings.syntax.h4"),
            colors.h4.clone(),
            |c, v| c.h4 = v,
        ),
        (
            "syntax-h5",
            tr!("settings.syntax.h5"),
            colors.h5.clone(),
            |c, v| c.h5 = v,
        ),
        (
            "syntax-h6",
            tr!("settings.syntax.h6"),
            colors.h6.clone(),
            |c, v| c.h6 = v,
        ),
        (
            "syntax-inline-math",
            tr!("settings.syntax.inline_math"),
            colors.inline_math.clone(),
            |c, v| c.inline_math = v,
        ),
        (
            "syntax-block-math",
            tr!("settings.syntax.block_math"),
            colors.block_math.clone(),
            |c, v| c.block_math = v,
        ),
        (
            "syntax-bold",
            tr!("settings.syntax.bold"),
            colors.bold.clone(),
            |c, v| c.bold = v,
        ),
        (
            "syntax-italic",
            tr!("settings.syntax.italic"),
            colors.italic.clone(),
            |c, v| c.italic = v,
        ),
        (
            "syntax-inline-code",
            tr!("settings.syntax.inline_code"),
            colors.inline_code.clone(),
            |c, v| c.inline_code = v,
        ),
        (
            "syntax-code-block",
            tr!("settings.syntax.code_block"),
            colors.code_block.clone(),
            |c, v| c.code_block = v,
        ),
    ];

    let mut grid = v_flex().gap_1p5().pt_1();
    for pair in items.chunks(2) {
        let mut row = h_flex().gap_2();
        for (id, label, value, setter) in pair {
            row = row.child(color_picker(id, label.clone(), value.clone(), *setter, cx));
        }
        grid = grid.child(row);
    }

    v_flex()
        .gap_1()
        .pb_2()
        .child(
            h_flex()
                .gap_4()
                .py_2()
                .justify_between()
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_0p5()
                        .child(
                            div()
                                .text_sm()
                                .font_weight(FontWeight::MEDIUM)
                                .child(tr!("settings.syntax.title")),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(tr!("settings.syntax.description")),
                        ),
                )
                .child(
                    h_flex()
                        .gap_2()
                        .flex_none()
                        .child(
                            Button::new("syntax-reset")
                                .label(tr!("settings.syntax.reset"))
                                .xsmall()
                                .outline()
                                .on_click(|_, _, cx| {
                                    AppSettings::update(cx, |settings| {
                                        let enabled = settings.syntax_colors.enabled;
                                        settings.syntax_colors = crate::settings::SyntaxColors {
                                            enabled,
                                            ..Default::default()
                                        };
                                    });
                                }),
                        )
                        .child(
                            Switch::new("syntax-enabled")
                                .checked(colors.enabled)
                                .on_click(|checked, _, cx| {
                                    let on = *checked;
                                    AppSettings::update(cx, |settings| {
                                        settings.syntax_colors.enabled = on;
                                    });
                                }),
                        ),
                ),
        )
        .when(colors.enabled, |this| this.child(grid))
}

/// Opens a small dialog allowing the user to type any `#RRGGBB` hex color.
fn open_custom_color_dialog(
    label: SharedString,
    initial_hex: String,
    set: fn(&mut crate::settings::SyntaxColors, String),
    window: &mut Window,
    cx: &mut App,
) {
    let input = cx.new(|cx| InputState::new(window, cx).default_value(initial_hex));
    let input_for_ok = input.clone();
    window.open_dialog(cx, move |dialog, _, cx| {
        let input_view = input.clone();
        let input_ok = input_for_ok.clone();
        dialog
            .title(tr!("settings.syntax.custom_title", name = label.as_ref()))
            .w(px(360.))
            .child(
                v_flex()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(tr!("settings.syntax.custom_hint")),
                    )
                    .child(Input::new(&input_view)),
            )
            .footer(
                DialogFooter::new()
                    .child(
                        Button::new("custom-color-cancel")
                            .label(tr!("button.cancel"))
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        Button::new("custom-color-ok")
                            .label(tr!("button.ok"))
                            .primary()
                            .on_click(move |_, window, cx| {
                                let raw = input_ok.read(cx).value().to_string();
                                if let Some(normalized) = crate::settings::normalize_hex_color(&raw)
                                {
                                    AppSettings::update(cx, |settings| {
                                        set(&mut settings.syntax_colors, normalized);
                                    });
                                    window.close_dialog(cx);
                                } else {
                                    window.push_notification(
                                        Notification::error(tr!("settings.syntax.invalid_hex")),
                                        cx,
                                    );
                                }
                            }),
                    ),
            )
    });
}

/// The settings row that picks the interface language.
fn language_row(language: Option<String>, cx: &App) -> impl IntoElement {
    let name = |code: &str| {
        i18n::LANGUAGES
            .iter()
            .find(|(candidate, _)| *candidate == code)
            .map_or("English", |(_, name)| *name)
    };
    let system = tr!(
        "settings.language.system",
        language = name(i18n::system_language())
    );
    let chosen = language.as_deref().and_then(i18n::supported);
    let current = chosen.map_or(system.clone(), |code| SharedString::from(name(code)));
    h_flex()
        .gap_4()
        .py_2()
        .justify_between()
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_0p5()
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::MEDIUM)
                        .child(tr!("settings.language.title")),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(tr!("settings.language.description")),
                ),
        )
        .child(
            Button::new("language")
                .label(current)
                .small()
                .outline()
                .dropdown_caret(true)
                .dropdown_menu(move |menu, _, _| {
                    let mut menu = menu.item(
                        PopupMenuItem::new(system.clone())
                            .checked(chosen.is_none())
                            .on_click(|_, _, cx| {
                                AppSettings::update(cx, |settings| settings.language = None)
                            }),
                    );
                    for (code, name) in i18n::LANGUAGES {
                        menu = menu.item(
                            PopupMenuItem::new(name)
                                .checked(chosen == Some(code))
                                .on_click(move |_, _, cx| {
                                    AppSettings::update(cx, |settings| {
                                        settings.language = Some(code.to_string())
                                    })
                                }),
                        );
                    }
                    menu
                }),
        )
}

/// The settings row that picks System, Light, or Dark appearance.
fn appearance_row(appearance: Appearance, cx: &App) -> impl IntoElement {
    h_flex()
        .gap_4()
        .py_2()
        .justify_between()
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_0p5()
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::MEDIUM)
                        .child(tr!("settings.appearance.title")),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(tr!("settings.appearance.description")),
                ),
        )
        .child(
            Button::new("appearance-setting")
                .label(appearance_label(appearance))
                .small()
                .outline()
                .dropdown_caret(true)
                .dropdown_menu(move |menu, _, _| {
                    [Appearance::System, Appearance::Light, Appearance::Dark]
                        .into_iter()
                        .fold(menu, |menu, option| {
                            menu.item(
                                PopupMenuItem::new(appearance_label(option))
                                    .checked(appearance == option)
                                    .on_click(move |_, window, cx| {
                                        window.dispatch_action(Box::new(SetAppearance(option)), cx);
                                    }),
                            )
                        })
                }),
        )
}

fn appearance_label(appearance: Appearance) -> SharedString {
    match appearance {
        Appearance::System => tr!("menu.system"),
        Appearance::Light => tr!("menu.light"),
        Appearance::Dark => tr!("menu.dark"),
    }
}

fn appearance_trigger(appearance: Appearance, is_dark: bool) -> (IconName, SharedString) {
    if appearance == Appearance::System {
        (IconName::Monitor, tr!("menu.system"))
    } else if is_dark {
        (IconName::Sun, tr!("title.light"))
    } else {
        (IconName::Moon, tr!("title.dark"))
    }
}

fn reveal_label() -> SharedString {
    if cfg!(target_os = "macos") {
        tr!("menu.reveal_finder")
    } else {
        tr!("menu.show_in_folder")
    }
}

fn should_close_document_instead_of_window(tabs_enabled: bool, document_count: usize) -> bool {
    tabs_enabled || document_count > 1
}

fn should_replace_target(
    placement: Placement,
    tabs_enabled: bool,
    active_id: EntityId,
    target_id: EntityId,
    active_is_blank: bool,
    active_revision: u64,
    target_revision: u64,
) -> bool {
    let wants_replace = match placement {
        Placement::Default => !tabs_enabled,
        Placement::NewTab => false,
        Placement::ReplaceActive => true,
    };
    wants_replace
        && active_id == target_id
        && (active_is_blank || active_revision == target_revision)
}

/// The settings row that makes Malgel the app for Markdown files.
fn default_app_row(status: default_app::Status, cx: &App) -> impl IntoElement {
    let is_default = status == default_app::Status::Default;
    let description = if is_default {
        tr!("default_app.is_default")
    } else if default_app::CHOSEN_IN_SYSTEM_SETTINGS {
        tr!("default_app.windows_hint")
    } else {
        tr!("default_app.description")
    };
    let action = if is_default {
        h_flex()
            .gap_1()
            .text_sm()
            .text_color(cx.theme().muted_foreground)
            .child(Icon::new(IconName::Check).small())
            .child(tr!("default_app.default"))
            .into_any_element()
    } else {
        let label = if default_app::CHOSEN_IN_SYSTEM_SETTINGS {
            tr!("default_app.open_settings")
        } else {
            tr!("default_app.make_default")
        };
        Button::new("make-default")
            .label(label)
            .small()
            .outline()
            .on_click(|_, window, cx| {
                let note = match default_app::make_default(cx) {
                    Ok(default_app::Outcome::Done) => {
                        Notification::success(tr!("default_app.done"))
                    }
                    Ok(default_app::Outcome::SettingsOpened) => {
                        Notification::info(tr!("default_app.settings_opened"))
                    }
                    Err(message) => Notification::error(message),
                };
                window.push_notification(note, cx);
                window.refresh();
            })
            .into_any_element()
    };
    h_flex()
        .gap_4()
        .py_2()
        .justify_between()
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_0p5()
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::MEDIUM)
                        .child(tr!("default_app.title")),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(description),
                ),
        )
        .child(action)
}

/// Malgel's website, linked from the About dialog.
const WEBSITE: &str = "https://www.malgel.com";

/// Show the version, a one-line description, the website and the license.
pub fn open_about(window: &mut Window, cx: &mut App) {
    window.open_alert_dialog(cx, |alert, _, cx| {
        let muted = cx.theme().muted_foreground;
        alert
            .title("Malgel")
            .description(
                v_flex()
                    .gap_2()
                    .child(tr!("about.version", version = env!("CARGO_PKG_VERSION")))
                    .child(
                        Link::new("website")
                            .href(WEBSITE)
                            .child(WEBSITE.trim_start_matches("https://")),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child(tr!("about.license")),
                    ),
            )
            .ok_text(tr!("button.ok"))
    });
}

/// Ask before opening a web link (or an email address, or another app's
/// link) outside Malgel, as a document's links can lead anywhere.
fn confirm_external_link(url: String, window: &mut Window, cx: &mut App) {
    if window.has_active_dialog(cx) {
        return;
    }
    let web = url.starts_with("http://") || url.starts_with("https://");
    let dont_ask = Rc::new(Cell::new(false));
    window.open_alert_dialog(cx, move |alert, _, cx| {
        let (url, open_url) = (url.clone(), url.clone());
        let (checkbox, remember) = (dont_ask.clone(), dont_ask.clone());
        alert
            .title(if web {
                tr!("web_link.title_browser")
            } else {
                tr!("web_link.title")
            })
            .description(
                v_flex()
                    .gap_3()
                    .child(
                        div()
                            .px_2()
                            .py_1p5()
                            .rounded(cx.theme().radius)
                            .bg(cx.theme().muted)
                            .font_family(cx.theme().mono_font_family.clone())
                            .text_sm()
                            .text_color(cx.theme().foreground)
                            .child(url.chars().take(400).collect::<String>()),
                    )
                    .when(web, |this| {
                        this.child(
                            Checkbox::new("dont-ask")
                                .label(tr!("web_link.dont_ask"))
                                .checked(dont_ask.get())
                                .on_click(move |checked, window, _| {
                                    checkbox.set(*checked);
                                    window.refresh();
                                }),
                        )
                    }),
            )
            .footer(
                DialogFooter::new()
                    .justify_end()
                    .child(
                        Button::new("cancel")
                            .label(tr!("button.cancel"))
                            .outline()
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        Button::new("open")
                            .label(if web {
                                tr!("web_link.open_browser")
                            } else {
                                tr!("button.open")
                            })
                            .primary()
                            .on_click(move |_, window, cx| {
                                window.close_dialog(cx);
                                if remember.get() {
                                    AppSettings::update(cx, |settings| {
                                        settings.confirm_web_links = false
                                    });
                                }
                                cx.open_url(&open_url);
                            }),
                    ),
            )
    });
}

/// Ask before opening a linked file Malgel doesn't show itself (or a
/// folder) with the app the system uses for it.
fn confirm_open_file(path: PathBuf, window: &mut Window, cx: &mut App) {
    if window.has_active_dialog(cx) {
        return;
    }
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    let folder = path.is_dir();
    window.open_alert_dialog(cx, move |alert, _, _| {
        let path = path.clone();
        alert
            .title(tr!("file_link.title", name = name))
            .description(if folder {
                tr!("file_link.folder")
            } else {
                tr!("file_link.other")
            })
            .footer(
                DialogFooter::new()
                    .justify_end()
                    .child(
                        Button::new("cancel")
                            .label(tr!("button.cancel"))
                            .outline()
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        Button::new("open")
                            .label(tr!("button.open"))
                            .primary()
                            .on_click(move |_, window, cx| {
                                window.close_dialog(cx);
                                cx.open_with_system(&path);
                            }),
                    ),
            )
    });
}

fn default_dir(dir: Option<PathBuf>) -> PathBuf {
    dir.or_else(|| std::env::var_os("HOME").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("."))
}

fn heading_icon(level: u8) -> Icon {
    Icon::new(match level {
        1 => IconName::Heading1,
        2 => IconName::Heading2,
        3 => IconName::Heading3,
        _ => IconName::Heading,
    })
}

#[derive(Clone, Copy)]
enum ExportFormat {
    Html,
    Pdf,
    Docx,
}

impl ExportFormat {
    fn extension(self) -> &'static str {
        match self {
            ExportFormat::Html => "html",
            ExportFormat::Pdf => "pdf",
            ExportFormat::Docx => "docx",
        }
    }
}

/// A file name from the first heading, for documents never saved.
fn suggested_file_name(analysis: &Analysis, extension: &str) -> String {
    let stem: String = analysis
        .outline
        .first()
        .map(|heading| {
            heading
                .text
                .chars()
                .filter(|ch| !matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'))
                .take(60)
                .collect::<String>()
                .trim()
                .to_string()
        })
        .filter(|stem| !stem.is_empty())
        .unwrap_or_else(|| tr!("doc.untitled").to_string());
    format!("{stem}.{extension}")
}

fn group_thousands(value: usize) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (ix, ch) in digits.chars().enumerate() {
        if ix > 0 && (digits.len() - ix).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

impl Focusable for Workspace {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.update_window_title(window, cx);
        if !cx.has_active_drag() {
            if self.dragging_markdown || self.drop_zone.is_some() {
                self.clear_drop_state();
            }
            if self.tab_insert.is_some()
                || self.dragging_tab_detach
                || self.merge_hover
                || self.cross_window_hover.is_some()
            {
                self.tab_insert = None;
                self.dragging_tab_detach = false;
                self.merge_hover = false;
                self.cross_window_hover = None;
            }
        }
        // Keyboard and menu commands need a focused element inside the
        // workspace; reclaim focus when none is set or a virtualized Live
        // editor unmounted and left a dangling handle.
        if window.focused(cx).is_none() || !self.has_live_focus(window, cx) {
            let ws = cx.weak_entity();
            let focus = self.focus_handle.clone();
            window.defer(cx, move |window, cx| {
                let reclaim = ws
                    .update(cx, |this, cx| {
                        window.focused(cx).is_none() || !this.has_live_focus(window, cx)
                    })
                    .unwrap_or(false);
                if reclaim {
                    focus.focus(window, cx);
                }
            });
        }
        let settings = AppSettings::get(cx).clone();
        let focus_mode = settings.focus_mode;
        let show_files = settings.file_sidebar && !focus_mode;
        let show_outline = settings.outline_sidebar && !focus_mode;
        let document = self.active_document().clone();
        let rem = window.rem_size();
        let sidebar_range = rems(12.).to_pixels(rem)..rems(28.).to_pixels(rem);
        let files_width = rems(15.).to_pixels(rem);
        let outline_width = rems(14.).to_pixels(rem);
        let mut document_width = window.viewport_size().width;
        if show_files {
            document_width -= files_width;
        }
        if show_outline {
            document_width -= outline_width;
        }

        // Each arrangement of panes keeps its own sizes, so adding or
        // removing a sidebar starts it at its natural width.
        let mut main = h_resizable(match (show_files, show_outline) {
            (true, true) => "panes-files-outline",
            (true, false) => "panes-files",
            (false, true) => "panes-outline",
            (false, false) => "panes",
        });
        if show_files {
            main = main.child(
                resizable_panel()
                    .size(files_width)
                    .size_range(sidebar_range.clone())
                    .child(self.file_tree.clone()),
            );
        }
        let shows_tabs = self.shows_tabs(cx);
        let dragging_md = self.dragging_markdown;
        let dragging_tab_detach = self.dragging_tab_detach;
        let over_new_tab = dragging_md && self.drop_zone == Some(DropZone::NewTab);
        let over_replace = dragging_md && self.drop_zone == Some(DropZone::Replace);
        let primary = cx.theme().primary;
        let primary_fg = cx.theme().primary_foreground;
        let drop_target = cx.theme().drop_target;
        let surface_bg = cx.theme().background;
        let ws_doc_drag = cx.weak_entity();
        let ws_strip_drag = cx.weak_entity();
        let ws_root_drag = cx.weak_entity();
        main = main.child(
            resizable_panel()
                .size(document_width)
                .size_range(rems(20.).to_pixels(rem)..Pixels::MAX)
                .child(
                    v_flex()
                        .size_full()
                        .when(shows_tabs, |this| this.child(self.render_tabs(window, cx)))
                        .when(!shows_tabs && dragging_md, |this| {
                            this.child(
                                h_flex()
                                    .id("tabs-drop-strip")
                                    .h(px(34.))
                                    .flex_none()
                                    .items_center()
                                    .justify_center()
                                    .border_b_1()
                                    .border_color(if over_new_tab {
                                        primary
                                    } else {
                                        primary.opacity(0.45)
                                    })
                                    .bg(if over_new_tab {
                                        primary.opacity(0.18)
                                    } else {
                                        cx.theme().tab_bar
                                    })
                                    .on_drop(cx.listener(Self::on_drop_paths_new_tab))
                                    .drag_over::<ExternalPaths>(move |style, paths, _, cx| {
                                        if has_markdown_paths(paths) {
                                            let ws = ws_strip_drag.clone();
                                            cx.defer(move |cx| {
                                                _ = ws.update(cx, |this, cx| {
                                                    this.set_drop_state(
                                                        true,
                                                        Some(DropZone::NewTab),
                                                        cx,
                                                    )
                                                });
                                            });
                                            style.bg(drop_target).border_b_2().border_color(primary)
                                        } else {
                                            style
                                        }
                                    })
                                    .child(
                                        div()
                                            .px_2p5()
                                            .py_0p5()
                                            .rounded_sm()
                                            .text_xs()
                                            .font_weight(FontWeight::MEDIUM)
                                            .bg(if over_new_tab {
                                                primary
                                            } else {
                                                primary.opacity(0.18)
                                            })
                                            .text_color(if over_new_tab {
                                                primary_fg
                                            } else {
                                                primary
                                            })
                                            .child(tr!("drop.new_tab")),
                                    ),
                            )
                        })
                        .child(
                            div()
                                .id("document-drop-zone")
                                .relative()
                                .flex_1()
                                .min_h_0()
                                .when(dragging_md || dragging_tab_detach, |this| {
                                    this.border_2().border_color(
                                        if over_replace || dragging_tab_detach {
                                            primary
                                        } else {
                                            primary.opacity(0.35)
                                        },
                                    )
                                })
                                .on_drag_move::<DraggedTab>(cx.listener(
                                    |this, event: &DragMoveEvent<DraggedTab>, _, cx| {
                                        if event.bounds.contains(&event.event.position) {
                                            let drag = event.drag(cx);
                                            let can_detach = drag.source.entity_id()
                                                != cx.entity_id()
                                                || this.documents.len() > 1;
                                            this.set_tab_drag_state(None, can_detach, cx);
                                        }
                                    },
                                ))
                                .on_drop::<DraggedTab>(cx.listener(
                                    |this, drag: &DraggedTab, window, cx| {
                                        if drag.source.entity_id() == cx.entity_id() {
                                            let screen_pos =
                                                window.bounds().origin + window.mouse_position();
                                            if !this.try_merge_tab_into_other_window(
                                                drag.doc_id,
                                                screen_pos,
                                                window,
                                                cx,
                                            ) {
                                                this.detach_tab_to_window(drag.doc_id, window, cx);
                                            }
                                        } else {
                                            this.adopt_tab(drag, None, true, window, cx);
                                        }
                                    },
                                ))
                                .on_drop(cx.listener(Self::on_drop_paths_replace))
                                .drag_over::<ExternalPaths>(move |style, paths, _, cx| {
                                    if has_markdown_paths(paths) {
                                        let ws = ws_doc_drag.clone();
                                        cx.defer(move |cx| {
                                            _ = ws.update(cx, |this, cx| {
                                                this.set_drop_state(
                                                    true,
                                                    Some(DropZone::Replace),
                                                    cx,
                                                )
                                            });
                                        });
                                        style.bg(drop_target).border_2().border_color(primary)
                                    } else {
                                        style
                                    }
                                })
                                .child(document)
                                .when(dragging_md, |this| {
                                    this.child(
                                        h_flex()
                                            .absolute()
                                            .top_3()
                                            .left_0()
                                            .right_0()
                                            .justify_center()
                                            .child(
                                                div()
                                                    .px_3()
                                                    .py_1()
                                                    .rounded_md()
                                                    .border_1()
                                                    .border_color(primary)
                                                    .text_xs()
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .bg(if over_replace {
                                                        primary
                                                    } else {
                                                        surface_bg.opacity(0.94)
                                                    })
                                                    .text_color(if over_replace {
                                                        primary_fg
                                                    } else {
                                                        primary
                                                    })
                                                    .child(tr!("drop.replace_current")),
                                            ),
                                    )
                                })
                                .when(dragging_tab_detach && !dragging_md, |this| {
                                    this.child(
                                        h_flex()
                                            .absolute()
                                            .top_3()
                                            .left_0()
                                            .right_0()
                                            .justify_center()
                                            .child(
                                                div()
                                                    .px_3()
                                                    .py_1()
                                                    .rounded_md()
                                                    .border_1()
                                                    .border_color(primary)
                                                    .text_xs()
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .bg(primary)
                                                    .text_color(primary_fg)
                                                    .child(tr!("tabs.drop_detach")),
                                            ),
                                    )
                                }),
                        ),
                ),
        );
        if show_outline {
            main = main.child(
                resizable_panel()
                    .size(outline_width)
                    .size_range(sidebar_range)
                    .child(self.render_outline(cx)),
            );
        }

        v_flex()
            .id("workspace")
            .key_context(WORKSPACE_CONTEXT)
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .on_action(cx.listener(Self::new_file))
            .on_action(cx.listener(Self::new_tab))
            .on_action(cx.listener(Self::open))
            .on_action(cx.listener(Self::open_recent))
            .on_action(cx.listener(Self::follow_link))
            .on_action(cx.listener(Self::view_diagram))
            .on_action(cx.listener(Self::open_folder))
            .on_action(cx.listener(Self::save))
            .on_action(cx.listener(Self::save_as))
            .on_action(cx.listener(Self::export_html))
            .on_action(cx.listener(Self::export_pdf))
            .on_action(cx.listener(Self::export_docx))
            .on_action(cx.listener(Self::copy_rich_text))
            .on_action(cx.listener(Self::reveal_in_folder))
            .on_action(cx.listener(Self::close_document))
            .on_action(cx.listener(Self::close_window))
            .on_action(cx.listener(Self::quit))
            .on_action(cx.listener(Self::set_layout))
            .on_action(cx.listener(Self::go_to_heading))
            .on_action(cx.listener(|this, _: &Search, window, cx| {
                this.with_active(window, cx, |doc, window, cx| doc.find(false, window, cx))
            }))
            .on_action(cx.listener(|this, _: &Replace, window, cx| {
                this.with_active(window, cx, |doc, window, cx| doc.find(true, window, cx))
            }))
            .on_action(cx.listener(Self::toggle_appearance))
            .on_action(cx.listener(Self::toggle_focus_mode))
            .on_action(cx.listener(Self::open_settings))
            .on_action(cx.listener(|this, _: &NextTab, window, cx| {
                let next = (this.active + 1) % this.documents.len();
                this.activate(next, window, cx);
            }))
            .on_action(cx.listener(|this, _: &PreviousTab, window, cx| {
                let count = this.documents.len();
                this.activate((this.active + count - 1) % count, window, cx);
            }))
            .on_action(cx.listener(|this, action: &ActivateTab, window, cx| {
                this.activate(action.0, window, cx)
            }))
            .on_action(cx.listener(|this, _: &Escape, window, cx| {
                if AppSettings::get(cx).focus_mode {
                    this.toggle(|settings| settings.focus_mode = false, cx);
                    this.focus_active(window, cx);
                } else {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|this, _: &ToggleScrollSync, _, cx| {
                this.toggle(|settings| settings.scroll_sync = !settings.scroll_sync, cx)
            }))
            .on_action(cx.listener(|this, _: &ToggleSoftWrap, _, cx| {
                this.toggle(|settings| settings.soft_wrap = !settings.soft_wrap, cx)
            }))
            .on_action(cx.listener(|this, _: &ToggleLineNumbers, _, cx| {
                this.toggle(
                    |settings| settings.line_numbers = !settings.line_numbers,
                    cx,
                )
            }))
            .on_action(cx.listener(|this, _: &ToggleTabs, _, cx| {
                this.toggle(|settings| settings.tabs = !settings.tabs, cx)
            }))
            .on_action(cx.listener(|this, _: &ToggleFileSidebar, _, cx| {
                this.toggle(
                    |settings| settings.file_sidebar = !settings.file_sidebar,
                    cx,
                )
            }))
            .on_action(cx.listener(|this, _: &ToggleOutline, _, cx| {
                this.toggle(
                    |settings| settings.outline_sidebar = !settings.outline_sidebar,
                    cx,
                )
            }))
            .on_action(cx.listener(|this, _: &ToggleSpellCheck, _, cx| {
                this.toggle(|settings| settings.spell_check = !settings.spell_check, cx)
            }))
            .on_action(cx.listener(|this, _: &ToggleRestoreSession, _, cx| {
                this.toggle(
                    |settings| settings.restore_session = !settings.restore_session,
                    cx,
                )
            }))
            .on_action(cx.listener(|this, action: &SetSpellLanguage, _, cx| {
                let language = action.0.to_string();
                this.toggle(
                    |settings| {
                        settings.spell_language = Some(language);
                        settings.spell_check = true;
                    },
                    cx,
                );
            }))
            .on_action(
                cx.listener(|this, action: &ReplaceMisspelling, window, cx| {
                    let action = action.clone();
                    this.with_active(window, cx, |doc, window, cx| {
                        doc.replace_misspelling(&action, window, cx)
                    });
                }),
            )
            .on_action(cx.listener(|this, action: &AddToDictionary, _, cx| {
                spell::add_to_personal(&action.0);
                this.recheck_spelling(cx);
            }))
            .on_action(|_: &About, window, cx| open_about(window, cx))
            .on_action(cx.listener(|this, _: &ZoomIn, _, cx| this.zoom(1., cx)))
            .on_action(cx.listener(|this, _: &ZoomOut, _, cx| this.zoom(-1., cx)))
            .on_action(cx.listener(|this, _: &ZoomReset, _, cx| this.zoom(0., cx)))
            .on_action(cx.listener(|this, _: &TidyTable, window, cx| {
                this.with_active(window, cx, |doc, window, cx| doc.tidy_table(window, cx))
            }))
            .on_action(cx.listener(|this, _: &Bold, window, cx| {
                this.with_active(window, cx, |doc, window, cx| {
                    doc.inline(format::Inline::Bold, window, cx)
                })
            }))
            .on_action(cx.listener(|this, _: &Italic, window, cx| {
                this.with_active(window, cx, |doc, window, cx| {
                    doc.inline(format::Inline::Italic, window, cx)
                })
            }))
            .on_action(cx.listener(|this, _: &Strikethrough, window, cx| {
                this.with_active(window, cx, |doc, window, cx| {
                    doc.inline(format::Inline::Strikethrough, window, cx)
                })
            }))
            .on_action(cx.listener(|this, _: &InlineCode, window, cx| {
                this.with_active(window, cx, |doc, window, cx| {
                    doc.inline(format::Inline::Code, window, cx)
                })
            }))
            .on_action(cx.listener(|this, _: &InsertLink, window, cx| {
                this.with_active(window, cx, |doc, window, cx| {
                    doc.apply_edit(format::insert_link, window, cx)
                })
            }))
            .on_action(cx.listener(|this, _: &CodeBlock, window, cx| {
                this.with_active(window, cx, |doc, window, cx| {
                    doc.apply_edit(format::insert_code_block, window, cx)
                })
            }))
            .on_action(cx.listener(|this, action: &Heading, window, cx| {
                let level = action.0;
                this.with_active(window, cx, |doc, window, cx| {
                    doc.block(format::Block::Heading(level), window, cx)
                })
            }))
            .on_action(cx.listener(|this, _: &Quote, window, cx| {
                this.with_active(window, cx, |doc, window, cx| {
                    doc.block(format::Block::Quote, window, cx)
                })
            }))
            .on_action(cx.listener(|this, _: &BulletList, window, cx| {
                this.with_active(window, cx, |doc, window, cx| {
                    doc.block(format::Block::BulletList, window, cx)
                })
            }))
            .on_action(cx.listener(|this, _: &NumberedList, window, cx| {
                this.with_active(window, cx, |doc, window, cx| {
                    doc.block(format::Block::NumberedList, window, cx)
                })
            }))
            .on_action(cx.listener(|this, _: &TaskList, window, cx| {
                this.with_active(window, cx, |doc, window, cx| {
                    doc.block(format::Block::TaskList, window, cx)
                })
            }))
            .on_drag_move::<DraggedTab>(cx.listener(
                |this, event: &DragMoveEvent<DraggedTab>, window, cx| {
                    if event.drag(cx).source.entity_id() == cx.entity_id() {
                        let pos = event.event.position;
                        this.pending_tab_drag = Some((event.drag(cx).doc_id, pos));
                        let viewport = window.viewport_size();
                        let outside = pos.x < px(0.)
                            || pos.y < px(0.)
                            || pos.x > viewport.width
                            || pos.y > viewport.height;
                        if outside {
                            let screen_pos = window.bounds().origin + pos;
                            this.update_cross_window_hover(window.window_handle(), screen_pos, cx);
                        } else if this.cross_window_hover.is_some() {
                            this.clear_cross_window_hover(cx);
                        }
                    }
                },
            ))
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, event: &MouseUpEvent, window, cx| {
                    let pos = event.position;
                    let viewport = window.viewport_size();
                    let outside = pos.x < px(0.)
                        || pos.y < px(0.)
                        || pos.x > viewport.width
                        || pos.y > viewport.height;
                    if outside && this.pending_tab_drag.is_some() {
                        let screen_pos = window.bounds().origin + pos;
                        cx.defer_in(window, move |this, window, cx| {
                            if let Some((doc_id, _)) = this.pending_tab_drag.take() {
                                this.tab_insert = None;
                                this.dragging_tab_detach = false;
                                if this
                                    .try_merge_tab_into_other_window(doc_id, screen_pos, window, cx)
                                {
                                    return;
                                }
                                if this.documents.len() > 1 {
                                    this.detach_tab_to_window(doc_id, window, cx);
                                } else {
                                    cx.notify();
                                }
                            }
                        });
                    }
                }),
            )
            .on_drop::<DraggedTab>(cx.listener(|this, drag: &DraggedTab, window, cx| {
                if drag.source.entity_id() == cx.entity_id() {
                    let screen_pos = window.bounds().origin + window.mouse_position();
                    if !this.try_merge_tab_into_other_window(drag.doc_id, screen_pos, window, cx) {
                        this.detach_tab_to_window(drag.doc_id, window, cx);
                    }
                } else {
                    this.adopt_tab(drag, None, true, window, cx);
                }
            }))
            .on_drop(cx.listener(Self::on_drop_paths))
            .drag_over::<ExternalPaths>(move |style, paths, _, cx| {
                let has_md = has_markdown_paths(paths);
                let ws = ws_root_drag.clone();
                cx.defer(move |cx| {
                    _ = ws.update(cx, |this, cx| {
                        let next_zone = if has_md { this.drop_zone } else { None };
                        this.set_drop_state(has_md, next_zone, cx);
                    });
                });
                style.bg(cx.theme().drop_target)
            })
            .child(self.render_title_bar(window, cx))
            .child(div().flex_1().min_h_0().overflow_hidden().child(main))
            .when(!focus_mode, |this| this.child(self.render_status_bar(cx)))
    }
}

impl Workspace {
    /// Open files handed over by the system while running (macOS "Open
    /// with", a second launch).
    pub fn open_external(
        &mut self,
        paths: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let documents: Vec<PathBuf> = paths.into_iter().filter(|path| path.is_file()).collect();
        if !documents.is_empty() {
            self.open_paths(documents, window, cx);
        }
    }
}

/// Markdown/text paths contained in an external drag payload.
fn markdown_paths_in(paths: &[PathBuf]) -> Vec<PathBuf> {
    paths
        .iter()
        .filter(|path| is_markdown_path(path))
        .cloned()
        .collect()
}

fn markdown_paths(paths: &ExternalPaths) -> Vec<PathBuf> {
    markdown_paths_in(paths.paths())
}

fn has_markdown_paths(paths: &ExternalPaths) -> bool {
    paths.paths().iter().any(|path| is_markdown_path(path))
}

/// Measure the width needed by the non-macOS top-level menu bar labels so the
/// occluded menu container ends right after the last menu item.
fn menu_bar_width(window: &Window, cx: &App) -> Pixels {
    let labels = [
        tr!("menu.file"),
        tr!("menu.edit"),
        tr!("menu.format"),
        tr!("menu.view"),
        tr!("menu.help"),
    ];
    let text_style = window.text_style();
    let font_size = gpui_kit::rems(0.875).to_pixels(window.rem_size());
    let text_system = window.text_system();
    let mut total = px(0.);
    for (ix, label) in labels.iter().enumerate() {
        let run = text_style.to_run(label.len());
        let label_w = text_system
            .shape_line(label.clone(), font_size, &[run], None)
            .width;
        // `Button::small().compact()` uses `px_1p5()` on each side and `min_w_6()`.
        total += (label_w + px(12.)).max(px(24.));
        if ix > 0 {
            // `AppMenuBar` separates items with `gap_x_1()`.
            total += px(4.);
        }
    }
    let _ = cx;
    total + px(4.)
}

/// Where the last session's window was, if it still fits a display.
pub fn restored_bounds(cx: &App) -> Option<WindowBounds> {
    let placement = Session::load()?.window?;
    if !AppSettings::get(cx).restore_session {
        return None;
    }
    let bounds = Bounds::new(
        gpui_kit::point(px(placement.x), px(placement.y)),
        gpui_kit::size(
            px(placement.width.max(560.)),
            px(placement.height.max(360.)),
        ),
    );
    let visible = cx.displays().iter().any(|display| {
        let area = display.bounds();
        area.intersects(&bounds)
    });
    let bounds = if placement.maximized {
        WindowBounds::Maximized(bounds)
    } else {
        WindowBounds::Windowed(bounds)
    };
    visible.then_some(bounds)
}

trait TestBoundsExt: Sized {
    fn map_test_bounds(self, _name: &'static str) -> Self;
}

#[cfg(test)]
impl<T: gpui_kit::component::ElementExt> TestBoundsExt for T {
    fn map_test_bounds(self, name: &'static str) -> Self {
        self.on_prepaint(move |bounds, _, _| tests::record_title_bar_bounds(name, bounds))
    }
}

#[cfg(not(test))]
impl<T> TestBoundsExt for T {
    #[inline(always)]
    fn map_test_bounds(self, _name: &'static str) -> Self {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_thousands() {
        assert_eq!(group_thousands(0), "0");
        assert_eq!(group_thousands(999), "999");
        assert_eq!(group_thousands(1_000), "1,000");
        assert_eq!(group_thousands(1_234_567), "1,234,567");
    }

    #[test]
    fn suggests_file_name_from_first_heading() {
        let analysis = Analysis::of("# Q3: Plans/Goals?\n\nBody");
        assert_eq!(suggested_file_name(&analysis, "md"), "Q3 PlansGoals.md");
        assert_eq!(
            suggested_file_name(&Analysis::default(), "html"),
            format!("{}.html", tr!("doc.untitled"))
        );
    }

    #[test]
    fn close_document_keeps_window_when_multiple_documents_exist() {
        assert!(!should_close_document_instead_of_window(false, 1));
        assert!(should_close_document_instead_of_window(true, 1));
        assert!(should_close_document_instead_of_window(false, 2));
        assert!(should_close_document_instead_of_window(true, 2));
    }

    #[gpui_kit::test]
    fn load_path_replacement_guards_edits_and_other_tabs(cx: &mut gpui_kit::TestAppContext) {
        let (target_id, other_id) = cx.update(|cx| {
            let a = cx.new(|_| ()).entity_id();
            let b = cx.new(|_| ()).entity_id();
            (a, b)
        });

        assert!(should_replace_target(
            Placement::Default,
            false,
            target_id,
            target_id,
            false,
            3,
            3
        ));
        assert!(should_replace_target(
            Placement::ReplaceActive,
            true,
            target_id,
            target_id,
            false,
            5,
            5
        ));
        assert!(should_replace_target(
            Placement::Default,
            false,
            target_id,
            target_id,
            true,
            9,
            5
        ));
        assert!(!should_replace_target(
            Placement::Default,
            true,
            target_id,
            target_id,
            true,
            0,
            0
        ));
        assert!(!should_replace_target(
            Placement::NewTab,
            false,
            target_id,
            target_id,
            true,
            0,
            0
        ));
        assert!(!should_replace_target(
            Placement::Default,
            false,
            other_id,
            target_id,
            true,
            0,
            0
        ));
        assert!(!should_replace_target(
            Placement::Default,
            false,
            target_id,
            target_id,
            false,
            4,
            3
        ));
    }

    #[test]
    fn appearance_trigger_reflects_mode() {
        let (icon, tooltip) = appearance_trigger(Appearance::System, false);
        assert_eq!(icon, IconName::Monitor);
        assert_eq!(tooltip, tr!("menu.system"));

        let (icon, tooltip) = appearance_trigger(Appearance::System, true);
        assert_eq!(icon, IconName::Monitor);
        assert_eq!(tooltip, tr!("menu.system"));

        let (icon, tooltip) = appearance_trigger(Appearance::Light, false);
        assert_eq!(icon, IconName::Moon);
        assert_eq!(tooltip, tr!("title.dark"));

        let (icon, tooltip) = appearance_trigger(Appearance::Dark, true);
        assert_eq!(icon, IconName::Sun);
        assert_eq!(tooltip, tr!("title.light"));
    }

    #[gpui_kit::test]
    fn new_tab_adds_document_without_changing_tabs_setting(cx: &mut gpui_kit::TestAppContext) {
        let (workspace, cx) = {
            cx.update(|cx| {
                gpui_kit::init(cx);
                crate::themes::init(
                    crate::settings::Settings {
                        tabs: false,
                        focus_mode: false,
                        ..crate::settings::Settings::default()
                    },
                    cx,
                );
            });
            cx.add_window_view(|window, cx| {
                let menu_bar = crate::menus::init(cx);
                Workspace::new(Vec::new(), menu_bar, window, cx)
            })
        };

        cx.update(|window, cx| {
            let initial_count = workspace.read(cx).documents.len();
            workspace.update(cx, |ws, cx| {
                ws.new_tab(&NewTab, window, cx);
            });
            assert_eq!(workspace.read(cx).documents.len(), initial_count + 1);
            assert_eq!(workspace.read(cx).active, initial_count);
            assert!(!AppSettings::get(cx).tabs);
            assert!(workspace.read(cx).shows_tabs(cx));
        });
    }

    #[gpui_kit::test]
    fn remove_and_replace_document_release_caches_cleanly(cx: &mut gpui_kit::TestAppContext) {
        let (workspace, cx) = {
            cx.update(|cx| {
                gpui_kit::init(cx);
                crate::themes::init(
                    crate::settings::Settings {
                        tabs: true,
                        focus_mode: false,
                        ..crate::settings::Settings::default()
                    },
                    cx,
                );
            });
            cx.add_window_view(|window, cx| {
                let menu_bar = crate::menus::init(cx);
                Workspace::new(Vec::new(), menu_bar, window, cx)
            })
        };

        cx.update(|window, cx| {
            let initial_count = workspace.read(cx).documents.len();
            let added = cx.new(|cx| {
                DocumentView::new(
                    "# Second\n\nBody".to_string(),
                    None,
                    LineEnding::Lf,
                    window,
                    cx,
                )
            });
            let added_id = added.entity_id();
            workspace.update(cx, |ws, cx| {
                ws.add_document(added, true, window, cx);
            });
            assert_eq!(workspace.read(cx).documents.len(), initial_count + 1);

            let replacement = cx.new(|cx| {
                DocumentView::new(
                    "# Replacement".to_string(),
                    None,
                    LineEnding::Lf,
                    window,
                    cx,
                )
            });
            let replacement_id = replacement.entity_id();
            workspace.update(cx, |ws, cx| {
                ws.replace_active(replacement, window, cx);
            });
            assert_eq!(workspace.read(cx).documents.len(), initial_count + 1);
            assert_eq!(
                workspace.read(cx).active_document().entity_id(),
                replacement_id
            );
            assert!(workspace.read(cx).document_index(added_id).is_none());

            workspace.update(cx, |ws, cx| {
                ws.remove_document(replacement_id, window, cx);
            });
            assert_eq!(workspace.read(cx).documents.len(), initial_count);
            assert!(workspace.read(cx).document_index(replacement_id).is_none());
        });
    }

    thread_local! {
        static TITLE_BAR_TEST_BOUNDS: std::cell::RefCell<std::collections::HashMap<&'static str, Bounds<Pixels>>> =
            std::cell::RefCell::new(std::collections::HashMap::new());
    }

    pub(super) fn record_title_bar_bounds(name: &'static str, bounds: Bounds<Pixels>) {
        TITLE_BAR_TEST_BOUNDS.with(|map| {
            map.borrow_mut().insert(name, bounds);
        });
    }

    #[gpui_kit::test]
    fn title_bar_regions_do_not_overlap_at_narrow_width(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::{VisualTestContext, size};

        let (workspace, cx) = {
            cx.update(|cx| {
                gpui_kit::init(cx);
                crate::themes::init(crate::settings::Settings::default(), cx);
            });
            cx.add_window_view(|window, cx| {
                let menu_bar = crate::menus::init(cx);
                Workspace::new(Vec::new(), menu_bar, window, cx)
            })
        };
        let cx: &mut VisualTestContext = cx;
        cx.update(|window, cx| {
            let doc = cx.new(|cx| {
                DocumentView::new(
                    "Body".to_string(),
                    Some(PathBuf::from(
                        "model_extract_yuan2023_differentiated_fare_subsidy.md",
                    )),
                    LineEnding::Lf,
                    window,
                    cx,
                )
            });
            workspace.update(cx, |ws, cx| {
                ws.add_document(doc, true, window, cx);
            });
        });
        for width in [560., 680., 780., 800., 1280.] {
            cx.simulate_resize(size(px(width), px(480.)));
            cx.update(|window, cx| {
                window.draw(cx).clear(cx);
            });
            {
                let (menus, title, buttons) = TITLE_BAR_TEST_BOUNDS.with(|map| {
                    let map = map.borrow();
                    (
                        map.get("menus").copied(),
                        map.get("title").copied(),
                        map.get("buttons").copied(),
                    )
                });
                let title = title.expect("title bounds");
                let buttons = buttons.expect("buttons bounds");
                let controls_w = if cfg!(target_os = "macos") { 0. } else { 102. };
                assert!(
                    title.right() <= buttons.left(),
                    "title ({title:?}) overlaps buttons ({buttons:?}) at width {width}"
                );
                assert!(
                    f32::from(buttons.right()) <= width - controls_w + 1.,
                    "buttons ({buttons:?}) pushed past window width {width} (controls_w={controls_w})"
                );
                if let Some(menus) = menus {
                    assert!(
                        menus.right() <= title.left(),
                        "menus ({menus:?}) overlaps title ({title:?}) at width {width}"
                    );
                    if width >= 800. {
                        assert!(
                            f32::from(menus.size.width) <= 260.,
                            "menus ({menus:?}) should hug labels tightly, not leave a wide dead zone"
                        );
                    }
                }
            }
            cx.update(|window, cx| window.simulate_next_frame(cx));
            cx.run_until_parked();
        }
    }

    #[test]
    fn recognizes_markdown_paths_in_external_drop() {
        let md = [PathBuf::from("paper.md")];
        let img = [PathBuf::from("diagram.png")];
        let mixed = [
            PathBuf::from("diagram.png"),
            PathBuf::from("notes.markdown"),
        ];
        assert!(!markdown_paths_in(&md).is_empty());
        assert!(markdown_paths_in(&img).is_empty());
        assert_eq!(
            markdown_paths_in(&mixed),
            vec![PathBuf::from("notes.markdown")]
        );
    }

    #[test]
    fn compute_insert_index_handles_forward_and_backward_moves() {
        assert_eq!(compute_insert_index(3, 0, 1, false), 0);
        assert_eq!(compute_insert_index(3, 0, 1, true), 1);
        assert_eq!(compute_insert_index(3, 0, 2, true), 2);
        assert_eq!(compute_insert_index(3, 2, 0, false), 0);
        assert_eq!(compute_insert_index(3, 2, 0, true), 1);
        assert_eq!(compute_insert_index(3, 1, 1, false), 1);
        assert_eq!(compute_insert_index(3, 1, 1, true), 1);
    }

    #[gpui_kit::test]
    fn reorder_tab_moves_and_tracks_active(cx: &mut gpui_kit::TestAppContext) {
        let (workspace, cx) = {
            cx.update(|cx| {
                gpui_kit::init(cx);
                crate::themes::init(
                    crate::settings::Settings {
                        tabs: true,
                        focus_mode: false,
                        ..crate::settings::Settings::default()
                    },
                    cx,
                );
            });
            cx.add_window_view(|window, cx| {
                let menu_bar = crate::menus::init(cx);
                Workspace::new(Vec::new(), menu_bar, window, cx)
            })
        };

        cx.update(|window, cx| {
            let b = cx.new(|cx| DocumentView::new("# B".into(), None, LineEnding::Lf, window, cx));
            let c = cx.new(|cx| DocumentView::new("# C".into(), None, LineEnding::Lf, window, cx));
            let (id_a, id_b, id_c) = {
                let a = workspace.read(cx).documents[0].entity_id();
                (a, b.entity_id(), c.entity_id())
            };
            workspace.update(cx, |ws, cx| {
                ws.add_document(b, true, window, cx);
                ws.add_document(c, false, window, cx);
                assert_eq!(ws.active_document().entity_id(), id_b);
                // Move A after C -> [B, C, A], active stays B (index 0).
                ws.reorder_tab(id_a, id_c, true, window, cx);
                let order: Vec<_> = ws.documents.iter().map(|d| d.entity_id()).collect();
                assert_eq!(order, vec![id_b, id_c, id_a]);
                assert_eq!(ws.active_document().entity_id(), id_b);
                assert_eq!(ws.active, 0);
                // Move A before B -> [A, B, C], active stays B (index 1).
                ws.reorder_tab(id_a, id_b, false, window, cx);
                let order: Vec<_> = ws.documents.iter().map(|d| d.entity_id()).collect();
                assert_eq!(order, vec![id_a, id_b, id_c]);
                assert_eq!(ws.active_document().entity_id(), id_b);
                assert_eq!(ws.active, 1);
                // Move C after A -> [A, C, B], active stays B (index 2).
                ws.reorder_tab(id_c, id_a, true, window, cx);
                let order: Vec<_> = ws.documents.iter().map(|d| d.entity_id()).collect();
                assert_eq!(order, vec![id_a, id_c, id_b]);
                assert_eq!(ws.active_document().entity_id(), id_b);
                assert_eq!(ws.active, 2);
            });
        });
    }

    #[gpui_kit::test]
    fn insert_target_for_local_pos_picks_before_after_and_tail(cx: &mut gpui_kit::TestAppContext) {
        let (a, b) = cx.update(|cx| (cx.new(|_| ()).entity_id(), cx.new(|_| ()).entity_id()));
        let tabs = vec![
            (
                a,
                Bounds::new(point(px(0.), px(0.)), size(px(100.), px(28.))),
            ),
            (
                b,
                Bounds::new(point(px(104.), px(0.)), size(px(100.), px(28.))),
            ),
        ];
        assert_eq!(
            insert_target_for_local_pos(&tabs, point(px(20.), px(14.))),
            (Some(a), false)
        );
        assert_eq!(
            insert_target_for_local_pos(&tabs, point(px(80.), px(14.))),
            (Some(a), true)
        );
        assert_eq!(
            insert_target_for_local_pos(&tabs, point(px(160.), px(14.))),
            (Some(b), true)
        );
        assert_eq!(
            insert_target_for_local_pos(&tabs, point(px(260.), px(14.))),
            (None, true)
        );
    }

    #[gpui_kit::test]
    fn merges_tab_back_across_root_wrapped_windows(cx: &mut gpui_kit::TestAppContext) {
        let (main_handle, main_ws, detached_handle, detached_ws, detached_doc_id) =
            cx.update(|cx| {
                gpui_kit::init(cx);
                crate::themes::init(crate::settings::Settings::default(), cx);
                let (main_handle, main_ws) = gpui_kit::open_window(
                    WindowOptions {
                        window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                            point(px(0.), px(0.)),
                            size(px(800.), px(600.)),
                        ))),
                        ..TitleBar::window_options()
                    },
                    cx,
                    |window, cx| {
                        let menu_bar = crate::menus::init(cx);
                        cx.new(|cx| Workspace::new(Vec::new(), menu_bar, window, cx))
                    },
                )
                .expect("open main window");
                let (detached_handle, detached_ws, detached_doc_id) = {
                    let mut doc_id = None;
                    let (h, ws) = gpui_kit::open_window(
                        WindowOptions {
                            window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                                point(px(900.), px(0.)),
                                size(px(600.), px(500.)),
                            ))),
                            ..TitleBar::window_options()
                        },
                        cx,
                        |window, cx| {
                            let menu_bar = crate::menus::init(cx);
                            let doc = cx.new(|cx| {
                                DocumentView::new(
                                    "Detached content".to_string(),
                                    None,
                                    LineEnding::Lf,
                                    window,
                                    cx,
                                )
                            });
                            doc_id = Some(doc.entity_id());
                            cx.new(|cx| Workspace::new_with_document(doc, menu_bar, window, cx))
                        },
                    )
                    .expect("open detached window");
                    (h, ws, doc_id.unwrap())
                };
                (
                    main_handle,
                    main_ws,
                    detached_handle,
                    detached_ws,
                    detached_doc_id,
                )
            });

        cx.update(|cx| {
            let main_bounds = main_handle
                .update(cx, |_, window, _| window.bounds())
                .unwrap();
            let drop_point = main_bounds.center();
            let merged = detached_handle
                .update(cx, |_, window, cx| {
                    detached_ws.update(cx, |ws, cx| {
                        ws.try_merge_tab_into_other_window(detached_doc_id, drop_point, window, cx)
                    })
                })
                .unwrap();
            assert!(
                merged,
                "detached tab should merge into Root-wrapped main window"
            );
            assert!(
                main_ws.read(cx).document_index(detached_doc_id).is_some(),
                "merged document entity must live inside main workspace"
            );
            assert!(
                !cx.windows().contains(&detached_handle),
                "emptied detached window must close after merging its last tab"
            );
        });
    }

    #[gpui_kit::test]
    fn detached_window_always_shows_tab_bar(cx: &mut gpui_kit::TestAppContext) {
        let (workspace, cx) = {
            cx.update(|cx| {
                gpui_kit::init(cx);
                crate::themes::init(
                    crate::settings::Settings {
                        tabs: false,
                        focus_mode: false,
                        ..crate::settings::Settings::default()
                    },
                    cx,
                );
            });
            cx.add_window_view(|window, cx| {
                let menu_bar = crate::menus::init(cx);
                let doc = cx.new(|cx| {
                    DocumentView::new("Detached".to_string(), None, LineEnding::Lf, window, cx)
                });
                Workspace::new_with_document(doc, menu_bar, window, cx)
            })
        };
        cx.update(|_, cx| {
            let ws = workspace.read(cx);
            assert!(ws.detached);
            assert_eq!(ws.documents.len(), 1);
            assert!(ws.shows_tabs(cx));
        });
    }

    #[gpui_kit::test]
    fn take_document_preserves_entity_and_keeps_valid_active(cx: &mut gpui_kit::TestAppContext) {
        let (workspace, cx) = {
            cx.update(|cx| {
                gpui_kit::init(cx);
                crate::themes::init(
                    crate::settings::Settings {
                        tabs: true,
                        focus_mode: false,
                        ..crate::settings::Settings::default()
                    },
                    cx,
                );
            });
            cx.add_window_view(|window, cx| {
                let menu_bar = crate::menus::init(cx);
                Workspace::new(Vec::new(), menu_bar, window, cx)
            })
        };

        cx.update(|window, cx| {
            let b = cx.new(|cx| {
                DocumentView::new("# Keep Alive".into(), None, LineEnding::Lf, window, cx)
            });
            let id_a = workspace.read(cx).documents[0].entity_id();
            let id_b = b.entity_id();
            let taken = workspace.update(cx, |ws, cx| {
                ws.add_document(b, true, window, cx);
                let taken = ws.take_document(id_b, window, cx).expect("taken doc");
                assert_eq!(taken.entity_id(), id_b);
                assert_eq!(ws.documents.len(), 1);
                assert_eq!(ws.active, 0);
                assert_eq!(ws.active_document().entity_id(), id_a);
                taken
            });
            assert_eq!(taken.read(cx).source().as_ref(), "# Keep Alive");
        });
    }

    #[gpui_kit::test]
    fn switching_tabs_hibernates_inactive_and_preserves_state(cx: &mut gpui_kit::TestAppContext) {
        let (workspace, cx) = {
            cx.update(|cx| {
                gpui_kit::init(cx);
                crate::themes::init(
                    crate::settings::Settings {
                        tabs: true,
                        focus_mode: false,
                        layout: Layout::Split,
                        ..crate::settings::Settings::default()
                    },
                    cx,
                );
            });
            cx.add_window_view(|window, cx| {
                let menu_bar = crate::menus::init(cx);
                Workspace::new(Vec::new(), menu_bar, window, cx)
            })
        };

        let (a, b) = cx.update(|window, cx| {
            let a = cx.new(|cx| {
                DocumentView::new(
                    "# Alpha\n\nBody text.".to_string(),
                    Some(PathBuf::from("alpha.md")),
                    LineEnding::Lf,
                    window,
                    cx,
                )
            });
            let b = cx.new(|cx| {
                DocumentView::new(
                    "# Beta\n\nSecond doc.".to_string(),
                    Some(PathBuf::from("beta.md")),
                    LineEnding::Lf,
                    window,
                    cx,
                )
            });
            workspace.update(cx, |ws, cx| {
                ws.replace_active(a.clone(), window, cx);
            });
            let editor = a.read(cx).editor().clone();
            a.update(cx, |doc, cx| {
                doc.set_cursor(7, window, cx);
            });
            editor.update(cx, |editor, cx| {
                editor.replace("!", window, cx);
            });
            (a, b)
        });
        cx.run_until_parked();

        cx.update(|window, cx| {
            assert!(a.read(cx).is_dirty());
            assert!(!a.read(cx).is_hibernated());

            // Activating B hibernates A and keeps B hydrated.
            workspace.update(cx, |ws, cx| {
                ws.add_document(b.clone(), true, window, cx);
            });
        });
        cx.run_until_parked();

        cx.update(|window, cx| {
            assert!(a.read(cx).is_hibernated());
            assert!(a.read(cx).is_preview_stale());
            assert!(!a.read(cx).is_editor_highlighted());
            assert_eq!(a.read(cx).preview_text(cx), "");
            assert!(!b.read(cx).is_hibernated());
            assert!(!b.read(cx).is_preview_stale());
            assert!(b.read(cx).is_editor_highlighted());

            // Switching back wakes A with dirty flag, text, path, and cursor intact.
            workspace.update(cx, |ws, cx| {
                ws.activate(0, window, cx);
            });
        });
        cx.run_until_parked();

        cx.update(|_, cx| {
            assert!(!a.read(cx).is_hibernated());
            assert!(!a.read(cx).is_preview_stale());
            assert!(a.read(cx).is_editor_highlighted());
            assert!(a.read(cx).is_dirty());
            assert_eq!(a.read(cx).path(), Some(&PathBuf::from("alpha.md")));
            assert_eq!(a.read(cx).cursor(cx), 8);
            assert!(a.read(cx).source().contains("!"));
            assert!(b.read(cx).is_hibernated());
            assert!(b.read(cx).is_preview_stale());
            assert!(!b.read(cx).is_editor_highlighted());
            assert_eq!(b.read(cx).preview_text(cx), "");
        });
    }

    #[gpui_kit::test]
    fn regression_30_cycles_layout_roundtrip_and_bg_reload(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::size;

        let dir = std::env::temp_dir().join(format!("malgel-regression-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let bg_path = dir.join("bg.md");
        let make_doc = |title: &str, extra: &str| {
            let mut s = format!("# {title}\n\n{extra}\n\nInline math $x^2 + y^2 = z^2$.\n\n");
            for i in 0..40 {
                s.push_str(&format!(
                    "## Section {i}\n\nParagraph {i} with **bold** and `code`.\n\n"
                ));
            }
            s
        };
        let bg_initial = make_doc("BgInitial", "Original body.");
        std::fs::write(&bg_path, &bg_initial).unwrap();

        let (workspace, cx) = {
            cx.update(|cx| {
                gpui_kit::init(cx);
                let mut settings = crate::settings::Settings {
                    tabs: true,
                    focus_mode: false,
                    restore_session: false,
                    layout: Layout::Live,
                    ..crate::settings::Settings::default()
                };
                settings.syntax_colors.enabled = true;
                crate::themes::init(settings, cx);
            });
            cx.add_window_view(|window, cx| {
                let menu_bar = crate::menus::init(cx);
                Workspace::new(Vec::new(), menu_bar, window, cx)
            })
        };

        let docs = cx.update(|window, cx| {
            let d0 = cx.new(|cx| {
                DocumentView::new(
                    bg_initial.clone(),
                    Some(bg_path.clone()),
                    LineEnding::Lf,
                    window,
                    cx,
                )
            });
            let d1 = cx.new(|cx| {
                DocumentView::new(make_doc("Doc1", "Body 1"), None, LineEnding::Lf, window, cx)
            });
            let d2 = cx.new(|cx| {
                DocumentView::new(make_doc("Doc2", "Body 2"), None, LineEnding::Lf, window, cx)
            });
            let d3 = cx.new(|cx| {
                DocumentView::new(make_doc("Doc3", "Body 3"), None, LineEnding::Lf, window, cx)
            });
            workspace.update(cx, |ws, cx| {
                ws.replace_active(d0.clone(), window, cx);
                ws.add_document(d1.clone(), false, window, cx);
                ws.add_document(d2.clone(), false, window, cx);
                ws.add_document(d3.clone(), false, window, cx);
            });
            vec![d0, d1, d2, d3]
        });
        cx.simulate_resize(size(px(1000.), px(640.)));
        cx.run_until_parked();
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
        });
        cx.run_until_parked();

        // Record non-zero caret and preview scroll on tab 0 (bg.md).
        cx.update(|window, cx| {
            docs[0].update(cx, |doc, cx| {
                doc.set_cursor(25, window, cx);
                doc.scroll_preview_to_item(12, cx);
            });
            window.draw(cx).clear(cx);
        });
        cx.run_until_parked();
        let saved_scroll_ix = cx.update(|_, cx| docs[0].read(cx).preview_scroll_top(cx).item_ix);
        assert!(
            saved_scroll_ix >= 10,
            "expected scrolled preview, got {saved_scroll_ix}"
        );

        // 1) 30 full tab-switch cycles: only active tab stays hydrated.
        for step in 1..=30 {
            let target = step % docs.len();
            cx.update(|window, cx| {
                workspace.update(cx, |ws, cx| {
                    ws.activate(target, window, cx);
                });
            });
            cx.run_until_parked();
            cx.update(|window, cx| {
                window.draw(cx).clear(cx);
                for (ix, doc) in docs.iter().enumerate() {
                    if ix == target {
                        assert!(
                            !doc.read(cx).is_hibernated(),
                            "active doc {ix} hibernated at step {step}"
                        );
                        assert!(
                            !doc.read(cx).is_preview_stale(),
                            "active doc {ix} preview stale at step {step}"
                        );
                        assert!(
                            !doc.read(cx).is_editor_highlighted(),
                            "live mode should not keep tree-sitter on doc {ix}"
                        );
                    } else {
                        assert!(
                            doc.read(cx).is_hibernated(),
                            "inactive doc {ix} not hibernated at step {step}"
                        );
                        assert!(
                            doc.read(cx).is_preview_stale(),
                            "inactive doc {ix} preview not stale at step {step}"
                        );
                        assert!(
                            !doc.read(cx).is_editor_highlighted(),
                            "inactive doc {ix} highlighted at step {step}"
                        );
                        assert_eq!(
                            doc.read(cx).preview_text(cx),
                            "",
                            "inactive doc {ix} kept preview text"
                        );
                    }
                }
            });
        }

        // Return to tab 0 and verify cursor + scroll survived 30 cycles.
        cx.update(|window, cx| {
            workspace.update(cx, |ws, cx| {
                ws.activate(0, window, cx);
            });
        });
        cx.run_until_parked();
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
        });
        cx.run_until_parked();
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
        });
        cx.update(|_, cx| {
            assert_eq!(docs[0].read(cx).cursor(cx), 25);
            let restored = docs[0].read(cx).preview_scroll_top(cx).item_ix;
            assert!(
                restored >= 8,
                "expected preview scroll restored near {saved_scroll_ix}, got {restored}"
            );
        });

        // 2) Live -> Editor -> Preview -> Split -> Live round-trip checks syntax_decorations + math + live editor.
        for layout in [Layout::Editor, Layout::Preview, Layout::Split, Layout::Live] {
            cx.update(|_, cx| {
                AppSettings::update(cx, |s| s.layout = layout);
            });
            cx.run_until_parked();
            cx.update(|window, cx| {
                window.draw(cx).clear(cx);
            });
            cx.run_until_parked();
            cx.update(|_, cx| {
                let d0 = docs[0].read(cx);
                match layout {
                    Layout::Editor => {
                        assert!(d0.is_editor_highlighted());
                        assert!(d0.is_preview_stale());
                        assert!(
                            d0.has_syntax_decorations(),
                            "Editor mode must compute syntax_spans + decorations after leaving Live"
                        );
                        assert!(!d0.has_live_editable());
                    }
                    Layout::Preview => {
                        assert!(!d0.is_editor_highlighted());
                        assert!(!d0.is_preview_stale());
                        assert!(d0.preview_text(cx).contains("$x^2 + y^2 = z^2$"));
                        assert!(!d0.has_live_editable());
                    }
                    Layout::Split => {
                        assert!(d0.is_editor_highlighted());
                        assert!(!d0.is_preview_stale());
                        assert!(
                            d0.has_syntax_decorations(),
                            "Split mode must keep syntax decorations"
                        );
                        assert!(d0.preview_text(cx).contains("$x^2 + y^2 = z^2$"));
                        assert!(!d0.has_live_editable());
                    }
                    Layout::Live => {
                        assert!(!d0.is_editor_highlighted());
                        assert!(!d0.is_preview_stale());
                        assert!(d0.preview_text(cx).contains("$x^2 + y^2 = z^2$"));
                        assert!(
                            d0.has_live_editable(),
                            "Live mode should reopen editable after round-trip"
                        );
                    }
                }
            });
        }

        // 3) External modification on a hibernated background tab keeps it hibernated, then wakes with new content.
        cx.update(|window, cx| {
            workspace.update(cx, |ws, cx| {
                ws.activate(1, window, cx);
            });
        });
        cx.run_until_parked();
        let bg_updated = make_doc("BgUpdatedExternally", "Reloaded body content.");
        std::fs::write(&bg_path, &bg_updated).unwrap();
        cx.update(|window, cx| {
            assert!(docs[0].read(cx).is_hibernated());
            let loaded = crate::document::load(&bg_path).unwrap();
            docs[0].update(cx, |doc, cx| {
                doc.reload(loaded.text, loaded.line_ending, window, cx);
            });
        });
        cx.run_until_parked();
        cx.update(|window, cx| {
            let d0 = docs[0].read(cx);
            assert!(
                d0.is_hibernated(),
                "reloading background tab must not wake it"
            );
            assert!(
                d0.is_preview_stale(),
                "reloading background tab must keep preview stale"
            );
            assert!(!d0.is_editor_highlighted());
            assert!(d0.source().contains("BgUpdatedExternally"));
            assert_eq!(d0.analysis().outline[0].text, "BgUpdatedExternally");

            workspace.update(cx, |ws, cx| {
                ws.activate(0, window, cx);
            });
        });
        cx.run_until_parked();
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
            let d0 = docs[0].read(cx);
            assert!(!d0.is_hibernated());
            assert!(!d0.is_preview_stale());
            assert!(d0.preview_text(cx).contains("Reloaded body content."));
        });

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui_kit::test]
    fn live_scrolled_unmounted_editor_still_toggles_sidebars_from_menu(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::{MouseButton, VisualTestContext, size};

        let (workspace, cx) = {
            cx.update(|cx| {
                gpui_kit::init(cx);
                crate::themes::init(
                    crate::settings::Settings {
                        tabs: false,
                        focus_mode: false,
                        restore_session: false,
                        file_sidebar: false,
                        outline_sidebar: false,
                        layout: Layout::Live,
                        ..crate::settings::Settings::default()
                    },
                    cx,
                );
            });
            let ws_slot = std::rc::Rc::new(std::cell::RefCell::new(None));
            let ws_slot_inner = ws_slot.clone();
            let (_root, cx) = cx.add_window_view(|window, cx| {
                let menu_bar = crate::menus::init(cx);
                let ws = cx.new(|cx| Workspace::new(Vec::new(), menu_bar, window, cx));
                *ws_slot_inner.borrow_mut() = Some(ws.clone());
                gpui_kit::component::Root::new(ws, window, cx)
            });
            let ws = ws_slot.borrow().clone().unwrap();
            (ws, cx)
        };
        let cx: &mut VisualTestContext = cx;
        cx.simulate_resize(size(px(1920.), px(1080.)));

        let long_doc = (0..220)
            .map(|i| format!("Paragraph {i}: filler line to push block 0 well off screen.\n\n"))
            .collect::<String>();
        cx.update(|window, cx| {
            let doc = cx.new(|cx| DocumentView::new(long_doc, None, LineEnding::Lf, window, cx));
            workspace.update(cx, |ws, cx| {
                ws.add_document(doc, true, window, cx);
            });
        });
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.update(|window, cx| window.draw(cx).clear(cx));

        // Scroll far past block 0 so the mounted `live_editor` unmounts, then
        // also place focus on an unmounted handle with no intervening render so
        // the test exercises the menu bar's capture-phase recovery guard.
        cx.update(|window, cx| {
            let doc = workspace.read(cx).active_document().clone();
            doc.update(cx, |d, cx| d.scroll_preview_to_item(200, cx));
            window.draw(cx).clear(cx);
            let dangling = cx.focus_handle();
            dangling.focus(window, cx);
            assert!(
                !workspace.read(cx).focus_handle.contains_focused(window, cx),
                "precondition: focus must be outside Workspace before clicking View"
            );
        });

        let menus = TITLE_BAR_TEST_BOUNDS
            .with(|map| map.borrow().get("menus").copied())
            .expect("menus bounds");
        let view_pt = point(menus.left() + px(115.), menus.center().y);
        cx.simulate_mouse_move(view_pt, None, Default::default());
        cx.simulate_mouse_down(view_pt, MouseButton::Left, Default::default());
        cx.simulate_mouse_up(view_pt, MouseButton::Left, Default::default());
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
            assert!(
                workspace.read(cx).focus_handle.contains_focused(window, cx),
                "opening View menu after scrolling Live doc must keep focus inside Workspace"
            );
            window.dispatch_action(Box::new(ToggleFileSidebar), cx);
            window.dispatch_action(Box::new(ToggleOutline), cx);
        });
        cx.run_until_parked();
        cx.update(|_, cx| {
            let settings = AppSettings::get(cx);
            assert!(
                settings.file_sidebar,
                "ToggleFileSidebar must succeed from View menu after scrolling off-screen"
            );
            assert!(
                settings.outline_sidebar,
                "ToggleOutline must succeed from View menu after scrolling off-screen"
            );
        });
    }

    #[gpui_kit::test]
    fn appearance_menu_opens_stays_open_and_toggles_closed(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::{MouseButton, VisualTestContext, size};

        let (workspace, cx) = {
            cx.update(|cx| {
                gpui_kit::init(cx);
                crate::themes::init(
                    crate::settings::Settings {
                        tabs: false,
                        focus_mode: false,
                        restore_session: false,
                        appearance: Appearance::System,
                        ..crate::settings::Settings::default()
                    },
                    cx,
                );
            });
            let ws_slot = std::rc::Rc::new(std::cell::RefCell::new(None));
            let ws_slot_inner = ws_slot.clone();
            let (_root, cx) = cx.add_window_view(|window, cx| {
                let menu_bar = crate::menus::init(cx);
                let ws = cx.new(|cx| Workspace::new(Vec::new(), menu_bar, window, cx));
                *ws_slot_inner.borrow_mut() = Some(ws.clone());
                gpui_kit::component::Root::new(ws, window, cx)
            });
            let ws = ws_slot.borrow().clone().unwrap();
            (ws, cx)
        };
        let cx: &mut VisualTestContext = cx;
        cx.simulate_resize(size(px(1280.), px(800.)));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.update(|window, cx| window.draw(cx).clear(cx));

        let buttons = TITLE_BAR_TEST_BOUNDS
            .with(|map| map.borrow().get("buttons").copied())
            .expect("buttons bounds");
        let app_pt = point(buttons.right() - px(20.), buttons.center().y);

        // Hover long enough for tooltip, then click to open the appearance menu.
        cx.simulate_mouse_move(app_pt, None, Default::default());
        cx.executor().advance_clock(Duration::from_millis(800));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.simulate_mouse_down(app_pt, MouseButton::Left, Default::default());
        cx.simulate_mouse_up(app_pt, MouseButton::Left, Default::default());

        for frame in 0..4 {
            cx.update(|window, cx| {
                window.draw(cx).clear(cx);
                assert!(
                    workspace.read(cx).appearance_menu.is_some(),
                    "appearance menu closed unexpectedly on frame {frame}"
                );
            });
            cx.executor().advance_clock(Duration::from_millis(16));
        }

        // Second click on the trigger closes it cleanly without reopening.
        cx.simulate_mouse_down(app_pt, MouseButton::Left, Default::default());
        cx.simulate_mouse_up(app_pt, MouseButton::Left, Default::default());
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
            assert!(
                workspace.read(cx).appearance_menu.is_none(),
                "second click on appearance button must close the menu"
            );
        });
    }
}
