//! The window, laid out like Apple Notes: a sidebar listing open files
//! (grouped by date, with a first-line preview) beside exactly one document.
//!
//! Tabs are lazy. Opening 500 files only records 500 paths; a file is read
//! from disk the first time its tab is shown. Files open in the lightweight
//! [`Viewer`]; ⌘E swaps in the full editor for that tab only. At most
//! `MAX_LIVE` tabs stay in memory; older clean ones fall back to `Cold`.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Icon, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    diff::{Diff, DiffFile, DiffMode, DiffState},
    input::{Editor, EditorState, Input, InputEvent, InputState, Position, TabSize},
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::doc::{self, DiskStamp, Loaded};
use crate::encoding::{self, TextFormat};
use crate::file_list::{self, FileMeta};
use crate::{folders, notes, recovery, style};
use crate::session::{self, Session, SessionTab};
use crate::text_index::{Bytes, Document};
use crate::viewer::{RichKind, Viewer};
use crate::{
    AddFolder, CloseTab, CompareWithCommit, CompareWithPrevious, CopyPath, DailyNote, FocusSearch, NewBoard, NewNote,
    RevealInFinder, ToggleSolidBackground, TogglePin, NextTab, OpenFile, PrevTab, Quit, ReopenClosed, Save, SelectTab, ToggleEdit,
    ToggleSidebar,
};

#[path = "palette.rs"]
mod palette;
pub use palette::{GoToHeading, QuickOpen};

/// Tabs kept in memory at once. Everything else is just a path.
const MAX_LIVE: usize = 12;
/// Closed tabs remembered for ⌘⇧T.
const MAX_CLOSED: usize = 50;
/// Files bigger than this are edited without syntax highlighting.
const MAX_EDIT_HIGHLIGHT_BYTES: usize = 32 * 1024;
const SIDEBAR_WIDTH: f32 = 290.;
const TOOLBAR_HEIGHT: f32 = 52.;
/// Room for the traffic lights, which sit inside the toolbar like in Notes.
const TRAFFIC_LIGHTS_WIDTH: f32 = 78.;

/// A unified diff of two text files (both decoded to UTF-8), for the diff view.
fn unified_diff(left: &std::path::Path, right: &std::path::Path) -> Result<String, String> {
    const MAX_COMPARE_BYTES: u64 = 8 * 1024 * 1024;
    let read = |path: &std::path::Path| -> Result<String, String> {
        let len = std::fs::metadata(path).map_err(|e| e.to_string())?.len();
        if len > MAX_COMPARE_BYTES {
            return Err(format!("{} is too large to compare (over 8 MB).", path.display()));
        }
        let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
        Ok(String::from_utf8_lossy(&encoding::decode(bytes).utf8).into_owned())
    };
    let (a, b) = (read(left)?, read(right)?);
    let name = |p: &std::path::Path| p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    Ok(similar::TextDiff::from_lines(&a, &b)
        .unified_diff()
        .context_radius(3)
        .header(&format!("a/{}", name(left)), &format!("b/{}", name(right)))
        .to_string())
}

/// `src/main.rs:42` or `src/main.rs:42:7` → the file and line (1-based), when
/// the path itself doesn't exist but the part before `:N` does.
fn split_line_suffix(path: &Path) -> (PathBuf, Option<usize>) {
    if path.exists() {
        return (path.to_path_buf(), None);
    }
    let text = path.to_string_lossy();
    let strip = |t: &str| -> Option<(String, usize)> {
        let (head, tail) = t.rsplit_once(':')?;
        tail.parse::<usize>().ok().map(|n| (head.to_string(), n))
    };
    if let Some((head, n)) = strip(&text) {
        if Path::new(&head).exists() {
            return (head.into(), Some(n));
        }
        if let Some((head, line)) = strip(&head).filter(|(h, _)| Path::new(h).exists()) {
            return (head.into(), Some(line));
        }
    }
    (path.to_path_buf(), None)
}

/// The file as of the last commit, written to a temporary file.
fn committed_copy(path: &Path) -> Result<PathBuf, String> {
    let dir = path.parent().ok_or("No folder")?;
    let name = path.file_name().ok_or("No file name")?.to_string_lossy().into_owned();
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .arg("show")
        .arg(format!("HEAD:./{name}"))
        .output()
        .map_err(|_| "Git is not installed.".to_string())?;
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        return Err(if err.contains("not a git repository") {
            "This file is not in a git repository.".into()
        } else {
            "This file has no committed version (new or untracked).".into()
        });
    }
    let tmp = std::env::temp_dir().join(format!("leaf-commit-{}", std::process::id()));
    std::fs::create_dir_all(&tmp).map_err(|e| e.to_string())?;
    let copy = tmp.join(&name);
    std::fs::write(&copy, output.stdout).map_err(|e| e.to_string())?;
    Ok(copy)
}

/// Notes hide their extension, like titles in Notes; other files show it.
fn display_title(path: &std::path::Path, note: bool) -> String {
    let name = if note { path.file_stem() } else { path.file_name() };
    name.map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| path.display().to_string())
}

pub fn init(cx: &mut App) {
    palette::init(cx);
    cx.bind_keys([
        KeyBinding::new("cmd-shift-p", TogglePin, Some("Workspace")),
        KeyBinding::new("alt-cmd-n", DailyNote, None),
        KeyBinding::new("alt-cmd-r", RevealInFinder, Some("Workspace")),
        KeyBinding::new("alt-cmd-c", CopyPath, Some("Workspace")),
        KeyBinding::new("cmd-o", OpenFile, None),
        KeyBinding::new("cmd-shift-o", AddFolder, None),
        KeyBinding::new("cmd-n", NewNote, None),
        KeyBinding::new("cmd-shift-n", NewBoard, None),
        KeyBinding::new("cmd-e", ToggleEdit, Some("Workspace")),
        KeyBinding::new("cmd-s", Save, Some("Workspace")),
        KeyBinding::new("cmd-w", CloseTab, Some("Workspace")),
        KeyBinding::new("cmd-shift-t", ReopenClosed, Some("Workspace")),
        KeyBinding::new("ctrl-tab", NextTab, Some("Workspace")),
        KeyBinding::new("ctrl-shift-tab", PrevTab, Some("Workspace")),
        KeyBinding::new("cmd-}", NextTab, Some("Workspace")),
        KeyBinding::new("cmd-{", PrevTab, Some("Workspace")),
        // Browser-style tab keys.
        KeyBinding::new("cmd-t", NewNote, None),
        KeyBinding::new("cmd-alt-right", NextTab, Some("Workspace")),
        KeyBinding::new("cmd-alt-left", PrevTab, Some("Workspace")),
        KeyBinding::new("cmd-1", SelectTab(0), Some("Workspace")),
        KeyBinding::new("cmd-2", SelectTab(1), Some("Workspace")),
        KeyBinding::new("cmd-3", SelectTab(2), Some("Workspace")),
        KeyBinding::new("cmd-4", SelectTab(3), Some("Workspace")),
        KeyBinding::new("cmd-5", SelectTab(4), Some("Workspace")),
        KeyBinding::new("cmd-6", SelectTab(5), Some("Workspace")),
        KeyBinding::new("cmd-7", SelectTab(6), Some("Workspace")),
        KeyBinding::new("cmd-8", SelectTab(7), Some("Workspace")),
        KeyBinding::new("cmd-9", SelectTab(usize::MAX), Some("Workspace")),
        KeyBinding::new("cmd-alt-s", ToggleSidebar, Some("Workspace")),
        KeyBinding::new("cmd-b", ToggleSidebar, Some("Workspace")),
        KeyBinding::new("cmd-alt-f", FocusSearch, Some("Workspace")),
        KeyBinding::new("cmd-shift-f", FocusSearch, Some("Workspace")),
        KeyBinding::new("cmd-shift-d", CompareWithPrevious, Some("Workspace")),
    ]);
}

enum TabState {
    /// Only the path is known. Costs a few hundred bytes.
    Cold,
    Loading,
    Viewing {
        viewer: Entity<Viewer>,
        _changes: Subscription,
        /// Board edits are saved as they happen.
        _board_edits: Subscription,
        /// ⌘-clicked paths and `file:line` references.
        _links: Subscription,
    },
    Editing {
        editor: Entity<EditorState>,
        /// Markdown / text: edited like Notes (system font, wrapped, no line numbers).
        prose: bool,
        /// The document the editor was opened from (for the status bar).
        doc: Arc<Document>,
        _changes: Subscription,
    },
    /// Shown instead of a document: binary or unreadable.
    Message(SharedString),
}

struct DocTab {
    id: u64,
    path: PathBuf,
    title: SharedString,
    state: TabState,
    dirty: bool,
    /// First visible line when the tab was evicted; restored on reload.
    top_line: usize,
    /// Encoding, BOM and line endings to write back on save.
    format: TextFormat,
    /// The file as last read or written by us.
    stamp: Option<DiskStamp>,
    /// Set when the file changed or vanished on disk while we had unsaved edits.
    conflict: Option<&'static str>,
    /// Date and first line for the sidebar; read from the first 2KB only.
    meta: Option<FileMeta>,
    peeking: bool,
    /// In the Leaf Notes folder: saved automatically and named from its first line.
    note: bool,
    /// Open in the editor as soon as it loads (a freshly created note).
    start_editing: bool,
    autosave: Option<Task<()>>,
    /// Debounced copy of unsaved text to the recovery folder.
    recovery_task: Option<Task<()>>,
    /// Find this text once the file has loaded (opened from a content search).
    pending_find: Option<String>,
    /// Opened by browsing a watched folder: listed there, not under Open
    /// Files, and not kept in the session.
    in_folder: bool,
    /// Listed under Pinned at the top of the sidebar.
    pinned: bool,
}

impl DocTab {
    fn new(id: u64, path: PathBuf) -> Self {
        let note = notes::is_note(&path);
        Self {
            id,
            title: display_title(&path, note).into(),
            path,
            state: TabState::Cold,
            dirty: false,
            top_line: 0,
            format: TextFormat::default(),
            stamp: None,
            conflict: None,
            meta: None,
            peeking: false,
            note,
            start_editing: false,
            autosave: None,
            recovery_task: None,
            pending_find: None,
            in_folder: false,
            pinned: false,
        }
    }

    fn modified(&self) -> Option<SystemTime> {
        self.meta.as_ref().and_then(|m| m.modified)
    }

    fn folder(&self) -> String {
        self.path
            .parent()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "/".into())
    }

    fn doc<'a>(&'a self, cx: &'a App) -> Option<&'a Arc<Document>> {
        match &self.state {
            TabState::Viewing { viewer, .. } => Some(viewer.read(cx).doc()),
            TabState::Editing { doc, .. } => Some(doc),
            _ => None,
        }
    }

    fn is_live(&self) -> bool {
        matches!(self.state, TabState::Viewing { .. } | TabState::Editing { .. })
    }

    /// Where the reader is: the viewer's top line or the editor's cursor line.
    fn current_line(&self, cx: &App) -> usize {
        match &self.state {
            TabState::Viewing { viewer, .. } => viewer.read(cx).top_line(cx),
            TabState::Editing { editor, .. } => editor_top_line(editor, cx),
            _ => self.top_line,
        }
    }
}

/// The first line visible in the editor (its cursor line before it has laid out).
fn editor_top_line(editor: &Entity<EditorState>, cx: &App) -> usize {
    let state = editor.read(cx);
    state.visible_row_range().map_or(state.cursor_position().line as usize, |rows| rows.start)
}

/// A side-by-side comparison of two files.
struct Compare {
    title: SharedString,
    /// `None`: the files are identical (or couldn't be read).
    state: Option<Entity<DiffState>>,
    message: Option<SharedString>,
}

/// Why a write didn't happen.
enum WriteError {
    /// The file changed on disk since we read it; ask before overwriting.
    Conflict,
    Failed(String),
}

/// One entry in the virtualized sidebar list.
#[derive(Clone, PartialEq)]
enum SidebarItem {
    Header { label: SharedString, first: bool },
    /// An open file (index into `tabs`).
    File { ix: usize, separator: bool },
    /// A file in the watched folder being shown.
    Entry { folder: usize, entry: usize, separator: bool },
}

/// A folder shown in the sidebar like a Notes folder.
struct WatchedFolder {
    root: PathBuf,
    name: SharedString,
    /// Newest first. Binary files stay here (so they aren't peeked again) but aren't shown.
    entries: Vec<FolderEntry>,
    /// The folder has more than `folders::MAX_FILES` files.
    truncated: bool,
    scanning: bool,
}

/// A file inside a watched folder. Not a tab (nothing is loaded) until opened.
struct FolderEntry {
    path: PathBuf,
    title: SharedString,
    subfolder: String,
    modified: Option<SystemTime>,
    len: u64,
    meta: Option<FileMeta>,
    peeking: bool,
}

/// Builds date-grouped sidebar rows with Notes-style separators.
struct RowGrouper {
    now: chrono::DateTime<chrono::Local>,
    items: Vec<SidebarItem>,
    group: Option<String>,
    previous_selected: Option<bool>,
}

impl RowGrouper {
    fn new() -> Self {
        Self { now: chrono::Local::now(), items: Vec::new(), group: None, previous_selected: None }
    }

    fn push(&mut self, modified: Option<SystemTime>, selected: bool, item: impl FnOnce(bool) -> SidebarItem) {
        let group = modified.map(|m| file_list::group_label(file_list::local(m), self.now)).unwrap_or_else(|| "Today".into());
        self.push_in(group, selected, item);
    }

    fn push_in(&mut self, group: String, selected: bool, item: impl FnOnce(bool) -> SidebarItem) {
        if self.group.as_ref() != Some(&group) {
            self.items.push(SidebarItem::Header { label: group.clone().into(), first: self.group.is_none() });
            self.group = Some(group);
            self.previous_selected = None;
        }
        // Thin inset lines between rows, hidden next to the highlighted one (like Notes).
        let separator = self.previous_selected == Some(false) && !selected;
        self.previous_selected = Some(selected);
        self.items.push(item(separator));
    }
}

/// What a sidebar row shows.
struct Row {
    title: String,
    date: String,
    snippet: String,
    folder: String,
    selected: bool,
}

pub struct Workspace {
    tabs: Vec<DocTab>,
    active: Option<u64>,
    /// Live tab ids, most recently shown first.
    recent: VecDeque<u64>,
    /// Recently closed `(path, line)`, newest last.
    closed: Vec<(PathBuf, usize)>,
    next_id: u64,
    focus: FocusHandle,
    sidebar_open: bool,
    /// Two files shown side by side (⌥-click a file in the sidebar).
    compare: Option<Compare>,
    /// Watched folders, and which one the sidebar shows (`None`: open files).
    folders: Vec<WatchedFolder>,
    scope: Option<usize>,
    /// Quick Open / Go to Heading, while shown.
    palette: Option<palette::Palette>,
    /// Opaque window instead of the translucent sidebar (saved in the session).
    solid: bool,
    applied_solid: Option<bool>,
    /// Sidebar search inside files: path → first matching line, for `content_query`.
    content_hits: HashMap<PathBuf, String>,
    content_query: String,
    _content_search: Option<Task<()>>,
    /// Re-checks the visible file on disk (live reload, log tailing).
    _disk_poll: Option<Task<()>>,
    sidebar_list: ListState,
    sidebar_items: Vec<SidebarItem>,
    search: Entity<InputState>,
    _search_events: Subscription,
    title: SharedString,
    _session_save: Option<Task<()>>,
}

impl Workspace {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        style::apply(Some(window), cx);
        cx.observe_window_appearance(window, |_, window, cx| style::apply(Some(window), cx))
        .detach();
        // Coming back to the app is when files have usually changed underneath us.
        cx.observe_window_activation(window, |this, window, cx| {
            if window.is_window_active() {
                if let Some(id) = this.active {
                    this.check_disk(id, window, cx);
                }
                if let Some(scope) = this.scope {
                    this.rescan(scope, cx);
                }
            }
        })
        .detach();
        // Live reload and log tailing: one `stat` of the visible file every
        // second while active, every 3 s in the background (watching a log in
        // a side window is a main use). No file watchers, no per-file timers.
        // The watched folder on show is re-listed every 3 s while active.
        let disk_poll = cx.spawn_in(window, async move |this, cx| {
            let mut tick: u32 = 0;
            loop {
                let active = this.update_in(cx, |_, window, _| window.is_window_active()).unwrap_or(false);
                cx.background_executor().timer(Duration::from_secs(if active { 1 } else { 3 })).await;
                tick = tick.wrapping_add(1);
                let alive = this.update_in(cx, |this, window, cx| {
                    if let Some(id) = this.active {
                        this.check_disk(id, window, cx);
                    }
                    if let Some(scope) = this.scope.filter(|_| active && tick % 3 == 0) {
                        this.rescan(scope, cx);
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        });
        let weak = cx.entity().downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            weak.update(cx, |this, cx| this.confirm_quit(window, cx)).unwrap_or(true)
        });
        // Quitting from the Dock, logout and restart skip our prompt: save notes
        // and keep a recovery copy of everything else that is unsaved.
        cx.on_app_quit(|this, cx| {
            let dirty: Vec<(u64, bool)> = this.tabs.iter().filter(|t| t.dirty).map(|t| (t.id, t.note)).collect();
            for (id, note) in dirty {
                if note {
                    let _ = this.write_tab(id, false, cx);
                }
                this.write_recovery(id, cx); // no-op once saved
            }
            session::save(&this.session(cx));
            async {}
        })
        .detach();
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search"));
        let search_events = cx.subscribe(&search, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.search_contents(cx);
                cx.notify();
            }
        });
        Self {
            tabs: Vec::new(),
            active: None,
            recent: VecDeque::new(),
            closed: Vec::new(),
            next_id: 1,
            focus,
            sidebar_open: true,
            compare: None,
            folders: Vec::new(),
            scope: None,
            palette: None,
            solid: false,
            applied_solid: Some(false), // the window is created translucent
            content_hits: Default::default(),
            content_query: String::new(),
            _content_search: None,
            _disk_poll: Some(disk_poll),
            sidebar_list: ListState::new(0, ListAlignment::Top, px(400.)),
            sidebar_items: Vec::new(),
            search,
            _search_events: search_events,
            title: SharedString::default(),
            _session_save: None,
        }
    }

    /// Adds tabs without reading anything; the first path becomes active.
    /// Returns the id of that tab.
    pub fn open_paths(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) -> Option<u64> {
        let mut first = None;
        let mut jump = None;
        for path in paths {
            let (path, line) = split_line_suffix(&path);
            let path = std::fs::canonicalize(&path).unwrap_or(path);
            if path.is_dir() {
                self.watch_folder(path, cx);
                continue;
            }
            let id = match self.tabs.iter_mut().find(|t| t.path == path) {
                Some(tab) => {
                    tab.in_folder = false;
                    tab.id
                }
                None => self.push_tab(path),
            };
            if first.is_none() {
                jump = line.map(|line| (id, line.saturating_sub(1)));
            }
            first.get_or_insert(id);
        }
        if let Some((id, line)) = jump {
            self.go_to_line_in(id, line, cx);
        }
        if let Some(id) = first {
            // Loading and focusing happen in `render`, which has a window.
            self.active = Some(id);
            self.schedule_session_save(cx);
        }
        self.peek_missing(cx);
        cx.notify();
        first
    }

    /// Reads dates and first lines for sidebar rows that don't have them yet.
    fn peek_missing(&mut self, cx: &mut Context<Self>) {
        let todo: Vec<(u64, PathBuf)> = self
            .tabs
            .iter_mut()
            .filter(|t| t.meta.is_none() && !t.peeking)
            .map(|t| {
                t.peeking = true;
                (t.id, t.path.clone())
            })
            .collect();
        if todo.is_empty() {
            return;
        }
        cx.spawn(async move |this, cx| {
            let metas = cx
                .background_executor()
                .spawn(async move { todo.into_iter().map(|(id, path)| (id, file_list::peek(&path))).collect::<Vec<_>>() })
                .await;
            this.update(cx, |this, cx| {
                for (id, meta) in metas {
                    if let Some(ix) = this.index_of(id) {
                        (this.tabs[ix].meta, this.tabs[ix].peeking) = (Some(meta), false);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Re-reads one row's date and first line (after a save or reload).
    fn refresh_meta(&mut self, id: u64, cx: &mut Context<Self>) {
        if let Some(ix) = self.index_of(id) {
            if !self.tabs[ix].peeking {
                self.tabs[ix].meta = None;
            }
        }
        self.peek_missing(cx);
    }

    /// Tab indices in sidebar order: most recently modified first, like Notes.
    fn display_order(&self) -> Vec<usize> {
        let now = SystemTime::now();
        let mut order: Vec<usize> = (0..self.tabs.len()).collect();
        order.sort_by_key(|&ix| std::cmp::Reverse(self.tabs[ix].modified().unwrap_or(now)));
        order
    }

    fn push_tab(&mut self, path: PathBuf) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.tabs.push(DocTab::new(id, path));
        id
    }

    // ── comparing files ────────────────────────────────────────────────────

    /// Compares the open file (left) with `other` (right), side by side.
    fn compare_with(&mut self, other: u64, cx: &mut Context<Self>) {
        let (Some(left), Some(right)) = (self.active_index(), self.index_of(other)) else { return };
        if left == right {
            return;
        }
        let (left_path, right_path) = (self.tabs[left].path.clone(), self.tabs[right].path.clone());
        let title: SharedString = format!("{}  ↔  {}", self.tabs[left].title, self.tabs[right].title).into();
        self.compare_files(title, move || Ok((left_path, right_path)), cx);
    }

    /// Compares the open file with its last committed version (`git show HEAD:file`).
    fn on_compare_commit(&mut self, _: &CompareWithCommit, _: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.active_tab() else { return };
        let path = tab.path.clone();
        let title: SharedString = format!("{}  ↔  last commit", tab.title).into();
        self.compare_files(title, move || committed_copy(&path).map(|old| (old, path)), cx);
    }

    /// Shows the difference of two files; `files` runs in the background and
    /// returns the (old, new) paths, or a message.
    fn compare_files(
        &mut self,
        title: SharedString,
        files: impl FnOnce() -> Result<(PathBuf, PathBuf), String> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        self.compare = Some(Compare { title: title.clone(), state: None, message: Some("Comparing…".into()) });
        cx.spawn(async move |this, cx| {
            let patch = cx
                .background_executor()
                .spawn(async move { files().and_then(|(left_path, right_path)| unified_diff(&left_path, &right_path)) })
                .await;
            this.update(cx, |this, cx| {
                let Some(compare) = this.compare.as_mut().filter(|c| c.title == title) else { return };
                match patch.map(|patch| DiffFile::parse(&patch)) {
                    Ok(Ok(files)) if !files.is_empty() => {
                        compare.state = Some(cx.new(|cx| DiffState::new(files, cx).with_mode(DiffMode::Split)));
                        compare.message = None;
                    }
                    Ok(Ok(_)) => compare.message = Some("The files are identical.".into()),
                    Ok(Err(err)) => compare.message = Some(format!("Could not show the difference: {}", err.message()).into()),
                    Err(err) => compare.message = Some(err.into()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    // ── searching inside open files ────────────────────────────────────────

    /// Looks inside every open file for the sidebar query, in the background,
    /// a moment after typing stops. Matches show their line as the preview.
    fn search_contents(&mut self, cx: &mut Context<Self>) {
        let query = self.search.read(cx).value().to_string();
        if query.chars().count() < 2 {
            self.content_hits.clear();
            self.content_query.clear();
            self._content_search = None;
            return;
        }
        let Some(matcher) = crate::viewer::build_matcher(&query) else { return };
        let targets: Vec<PathBuf> = match self.scope.and_then(|s| self.folders.get(s)) {
            Some(folder) => folder.entries.iter().filter(|e| !e.meta.as_ref().is_some_and(|m| m.binary)).map(|e| e.path.clone()).collect(),
            None => self.tabs.iter().filter(|t| !t.in_folder).map(|t| t.path.clone()).collect(),
        };
        self._content_search = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(200)).await;
            let hits = cx
                .background_executor()
                .spawn(async move {
                    targets
                        .into_iter()
                        .filter_map(|path| file_list::find_in_file(&path, &matcher).map(|line| (path, line)))
                        .collect::<HashMap<_, _>>()
                })
                .await;
            this.update(cx, |this, cx| {
                (this.content_hits, this.content_query) = (hits, query);
                cx.notify();
            })
            .ok();
        }));
    }

    /// The line inside `path` that matched the current sidebar search, if any.
    fn content_hit(&self, path: &Path, cx: &App) -> Option<&String> {
        (self.content_query == self.search.read(cx).value().as_ref()).then(|| self.content_hits.get(path)).flatten()
    }

    /// Opens a file from the sidebar; if it matched a content search, the
    /// find bar opens on that text.
    fn open_from_sidebar(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        self.activate(id, window, cx);
        let Some(ix) = self.index_of(id) else { return };
        if self.content_hit(&self.tabs[ix].path, cx).is_none() {
            return;
        }
        let query = self.content_query.clone();
        match &self.tabs[ix].state {
            TabState::Viewing { viewer, .. } => {
                viewer.clone().update(cx, |viewer, cx| viewer.find_text(&query, window, cx));
            }
            _ => self.tabs[ix].pending_find = Some(query),
        }
    }

    // ── watched folders ────────────────────────────────────────────────────

    /// Adds a folder to the sidebar, or shows it if it is already there.
    pub fn watch_folder(&mut self, root: PathBuf, cx: &mut Context<Self>) {
        let root = std::fs::canonicalize(&root).unwrap_or(root);
        let ix = self.add_folder(root);
        self.show_scope(Some(ix), cx);
    }

    fn add_folder(&mut self, root: PathBuf) -> usize {
        if let Some(ix) = self.folders.iter().position(|f| f.root == root) {
            return ix;
        }
        let name = root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| root.display().to_string());
        self.folders.push(WatchedFolder { root, name: name.into(), entries: Vec::new(), truncated: false, scanning: false });
        self.folders.len() - 1
    }

    /// Shows open files (`None`) or a watched folder in the sidebar.
    fn show_scope(&mut self, scope: Option<usize>, cx: &mut Context<Self>) {
        self.scope = scope.filter(|&s| s < self.folders.len());
        if let Some(scope) = self.scope {
            self.rescan(scope, cx);
        }
        self.search_contents(cx); // the search now covers other files
        self.schedule_session_save(cx);
        cx.notify();
    }

    fn unwatch_folder(&mut self, ix: usize, cx: &mut Context<Self>) {
        if ix >= self.folders.len() {
            return;
        }
        let root = self.folders.remove(ix).root;
        let active = self.active;
        let dropped: Vec<u64> = self
            .tabs
            .iter()
            .filter(|t| t.in_folder && t.path.starts_with(&root) && !t.dirty && Some(t.id) != active)
            .map(|t| t.id)
            .collect();
        self.tabs.retain(|t| !dropped.contains(&t.id));
        self.recent.retain(|id| !dropped.contains(id));
        for tab in self.tabs.iter_mut().filter(|t| t.in_folder && t.path.starts_with(&root)) {
            tab.in_folder = false;
        }
        self.scope = match self.scope {
            Some(s) if s == ix => None,
            Some(s) if s > ix => Some(s - 1),
            other => other,
        };
        self.search_contents(cx);
        self.schedule_session_save(cx);
        cx.notify();
    }

    /// Lists a folder again in the background. Files that didn't change keep
    /// their preview, so only new or changed files are peeked.
    fn rescan(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(folder) = self.folders.get_mut(ix) else { return };
        if folder.scanning {
            return;
        }
        folder.scanning = true;
        let root = folder.root.clone();
        cx.spawn(async move |this, cx| {
            let scan = cx.background_executor().spawn({
                let root = root.clone();
                async move { folders::scan(&root) }
            });
            let scan = scan.await;
            this.update(cx, |this, cx| {
                if let Some(ix) = this.folders.iter().position(|f| f.root == root) {
                    this.merge_scan(ix, scan, cx);
                }
            })
            .ok();
        })
        .detach();
    }

    fn merge_scan(&mut self, ix: usize, scan: folders::Scan, cx: &mut Context<Self>) {
        let folder = &mut self.folders[ix];
        folder.scanning = false;
        let mut old: HashMap<PathBuf, FolderEntry> = folder.entries.drain(..).map(|e| (e.path.clone(), e)).collect();
        let mut changed = folder.truncated != scan.truncated;
        folder.truncated = scan.truncated;
        for file in scan.files {
            let entry = match old.remove(&file.path) {
                Some(entry) if entry.modified == file.modified && entry.len == file.len => entry,
                _ => {
                    changed = true;
                    FolderEntry {
                        title: file.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default().into(),
                        subfolder: folders::subfolder(&folder.root, &file.path),
                        path: file.path,
                        modified: file.modified,
                        len: file.len,
                        meta: None,
                        peeking: false,
                    }
                }
            };
            folder.entries.push(entry);
        }
        changed |= !old.is_empty(); // files were deleted
        folder.entries.sort_by(|a, b| b.modified.cmp(&a.modified).then_with(|| a.path.cmp(&b.path)));
        if changed {
            self.peek_folder(ix, cx);
            cx.notify();
        }
    }

    /// Reads previews for folder files that don't have one yet.
    fn peek_folder(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(folder) = self.folders.get_mut(ix) else { return };
        let root = folder.root.clone();
        let todo: Vec<PathBuf> = folder
            .entries
            .iter_mut()
            .filter(|e| e.meta.is_none() && !e.peeking)
            .map(|e| {
                e.peeking = true;
                e.path.clone()
            })
            .collect();
        if todo.is_empty() {
            return;
        }
        cx.spawn(async move |this, cx| {
            let metas = cx
                .background_executor()
                .spawn(async move { todo.into_iter().map(|path| (file_list::peek(&path), path)).collect::<Vec<_>>() })
                .await;
            this.update(cx, |this, cx| {
                let Some(folder) = this.folders.iter_mut().find(|f| f.root == root) else { return };
                let mut metas: HashMap<PathBuf, FileMeta> = metas.into_iter().map(|(meta, path)| (path, meta)).collect();
                for entry in &mut folder.entries {
                    if let Some(meta) = metas.remove(&entry.path) {
                        (entry.meta, entry.peeking) = (Some(meta), false);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// The tab for `path`, created (cold, nothing read) if it isn't open.
    fn tab_for(&mut self, path: PathBuf, cx: &mut Context<Self>) -> u64 {
        match self.tabs.iter().find(|t| t.path == path) {
            Some(tab) => tab.id,
            None => {
                let id = self.push_tab(path);
                self.tabs.last_mut().expect("just pushed").in_folder = true;
                self.peek_missing(cx);
                id
            }
        }
    }

    /// Opens a watched folder's file; with `compare`, compares it with the open file instead.
    fn open_entry(&mut self, folder: usize, entry: usize, compare: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = self.folders.get(folder).and_then(|f| f.entries.get(entry)).map(|e| e.path.clone()) else {
            return;
        };
        let id = self.tab_for(path, cx);
        if compare {
            self.compare_with(id, cx);
        } else {
            self.compare = None;
            self.open_from_sidebar(id, window, cx);
        }
    }

    // ── session ────────────────────────────────────────────────────────────

    pub fn restore(&mut self, session: Session, cx: &mut Context<Self>) {
        let mut active = None;
        for (ix, saved) in session.tabs.into_iter().enumerate() {
            if !saved.path.is_file() || self.tabs.iter().any(|t| t.path == saved.path) {
                continue;
            }
            let id = self.push_tab(saved.path);
            let tab = self.tabs.last_mut().expect("just pushed");
            (tab.top_line, tab.pinned) = (saved.top_line, saved.pinned);
            if session.active == Some(ix) {
                active = Some(id);
            }
        }
        self.active = active.or(self.tabs.first().map(|t| t.id));
        self.closed = session.recent.into_iter().map(|path| (path, 0)).collect();
        self.solid = session.solid;
        if session.zoom > 0 {
            crate::viewer::set_font_scale_percent(session.zoom);
        }
        for root in session.folders.into_iter().filter(|root| root.is_dir()) {
            self.add_folder(root);
        }
        self.scope = session.scope.filter(|&s| s < self.folders.len());
        if let Some(scope) = self.scope {
            self.rescan(scope, cx);
        }
        if let Some(path) = session.folder_file.filter(|p| p.is_file()) {
            self.active = Some(self.tab_for(path, cx));
        }
        self.peek_missing(cx);
        cx.notify();
    }

    fn session(&self, cx: &App) -> Session {
        let kept: Vec<&DocTab> = self.tabs.iter().filter(|t| !t.in_folder).collect();
        Session {
            tabs: kept
                .iter()
                .map(|t| SessionTab { path: t.path.clone(), top_line: t.current_line(cx), pinned: t.pinned })
                .collect(),
            active: kept.iter().position(|t| Some(t.id) == self.active),
            folders: self.folders.iter().map(|f| f.root.clone()).collect(),
            scope: self.scope,
            folder_file: self.active_tab().filter(|t| t.in_folder).map(|t| t.path.clone()),
            recent: {
                let skip = self.closed.len().saturating_sub(MAX_CLOSED);
                self.closed.iter().skip(skip).map(|(path, _)| path.clone()).collect()
            },
            solid: self.solid,
            zoom: crate::viewer::font_scale_percent(),
        }
    }

    /// Saves the session a moment after the last change, not on every click.
    fn schedule_session_save(&mut self, cx: &mut Context<Self>) {
        self._session_save = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(1)).await;
            this.update(cx, |this, cx| session::save(&this.session(cx))).ok();
        }));
    }

    // ── tabs ───────────────────────────────────────────────────────────────

    fn index_of(&self, id: u64) -> Option<usize> {
        self.tabs.iter().position(|t| t.id == id)
    }

    fn active_index(&self) -> Option<usize> {
        self.active.and_then(|id| self.index_of(id))
    }

    fn active_tab(&self) -> Option<&DocTab> {
        self.active_index().map(|ix| &self.tabs[ix])
    }

    fn focus_tab(&self, ix: usize, window: &mut Window, cx: &mut App) {
        match &self.tabs[ix].state {
            TabState::Viewing { viewer, .. } => window.focus(&viewer.focus_handle(cx), cx),
            TabState::Editing { editor, .. } => editor.update(cx, |state, cx| state.focus(window, cx)),
            _ => window.focus(&self.focus, cx),
        }
    }

    fn activate(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        self.compare = None;
        self.active = Some(id);
        if let Some(ix) = self.index_of(id) {
            if self.tabs[ix].is_live() {
                self.focus_tab(ix, window, cx);
                self.touch(id, cx);
                self.check_disk(id, window, cx);
            }
        }
        self.schedule_session_save(cx);
        cx.notify();
    }

    fn activate_index(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(tab) = self.tabs.get(ix) {
            self.activate(tab.id, window, cx);
        }
    }

    /// Starts reading the active tab if it has never been loaded (or was evicted).
    fn load_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = self.active_index() else { return };
        let tab = &mut self.tabs[ix];
        if !matches!(tab.state, TabState::Cold) {
            return;
        }
        tab.state = TabState::Loading;
        let (id, path) = (tab.id, tab.path.clone());
        let started = Instant::now();
        cx.spawn_in(window, async move |this, cx| {
            let result = cx.background_executor().spawn(async move { doc::load(&path) }).await;
            this.update_in(cx, |this, window, cx| this.finish_load(id, result, started, window, cx))
                .ok();
        })
        .detach();
    }

    fn finish_load(
        &mut self,
        id: u64,
        result: std::io::Result<Loaded>,
        started: Instant,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ix) = self.index_of(id) else { return }; // closed while loading
        let read_time = started.elapsed();
        self.tabs[ix].state = match result {
            Ok(Loaded::Doc { mut doc, format, stamp }) => {
                let tab = &mut self.tabs[ix];
                (tab.format, tab.stamp, tab.conflict) = (format, Some(stamp), None);
                // Edits that were never saved (crash, Dock quit) come back as unsaved changes.
                if let Some(text) = recovery::load(&tab.path) {
                    if text.as_bytes() == doc.slice(0..doc.len()).as_ref() {
                        recovery::discard(&tab.path);
                    } else {
                        doc = Arc::new(Document::new(Bytes::Owned(text.into_bytes()), false));
                        tab.dirty = true;
                    }
                }
                let line = tab.top_line;
                self.viewing(ix, doc, line, cx)
            }
            Ok(Loaded::Binary { bytes }) => TabState::Message(
                format!("Binary file ({}), not shown.", doc::human_size(bytes)).into(),
            ),
            Err(err) => TabState::Message(format!("Could not open this file: {err}").into()),
        };
        if self.tabs[ix].is_live() {
            self.touch(id, cx);
            if self.active == Some(id) {
                self.focus_tab(ix, window, cx);
            }
            if std::mem::take(&mut self.tabs[ix].start_editing) {
                self.toggle_edit(ix, window, cx);
            }
            if let (Some(query), TabState::Viewing { viewer, .. }) = (self.tabs[ix].pending_find.take(), &self.tabs[ix].state) {
                viewer.clone().update(cx, |viewer, cx| viewer.find_text(&query, window, cx));
            }
        }
        let tab = &self.tabs[ix];
        if let Some(doc) = tab.doc(cx) {
            eprintln!(
                "[leaf] {} · {} · {} lines · {} · read+index {:?} · ready {:?}",
                tab.title,
                doc::human_size(doc.len() as u64),
                doc.line_count(),
                tab.format.label(),
                read_time,
                started.elapsed()
            );
        }
        cx.notify();
    }

    fn viewing(&self, ix: usize, doc: Arc<Document>, top_line: usize, cx: &mut Context<Self>) -> TabState {
        let path = self.tabs[ix].path.clone();
        let viewer = cx.new(|cx| Viewer::new(doc, &path, cx));
        if top_line > 0 {
            viewer.update(cx, |viewer, cx| viewer.scroll_to_line(top_line, cx));
        }
        // Repaint the status bar when the viewer's selection or progress changes.
        let changes = cx.observe(&viewer, |_, _, cx| cx.notify());
        let id = self.tabs[ix].id;
        let board_edits = cx.subscribe(&viewer, move |this, _, _: &crate::viewer::BoardEdited, cx| this.save_board(id, cx));
        let links = cx.subscribe(&viewer, |this, _, link: &crate::viewer::OpenLocation, cx| {
            let target = match link.line {
                Some(line) => PathBuf::from(format!("{}:{line}", link.path.display())),
                None => link.path.clone(),
            };
            this.open_paths(vec![target], cx);
        });
        TabState::Viewing { viewer, _changes: changes, _board_edits: board_edits, _links: links }
    }

    /// Marks `id` most recently used and evicts tabs beyond `MAX_LIVE`.
    fn touch(&mut self, id: u64, cx: &mut Context<Self>) {
        self.recent.retain(|&x| x != id);
        self.recent.push_front(id);
        let active = self.active;
        let mut kept = 0;
        let mut survivors = VecDeque::with_capacity(self.recent.len());
        for id in std::mem::take(&mut self.recent) {
            let Some(tab) = self.tabs.iter_mut().find(|t| t.id == id) else { continue };
            if !tab.is_live() {
                continue;
            }
            // Unsaved edits and the visible tab are never evicted.
            if kept < MAX_LIVE || tab.dirty || Some(id) == active {
                kept += 1;
                survivors.push_back(id);
                continue;
            }
            tab.top_line = tab.current_line(cx);
            tab.state = TabState::Cold;
        }
        self.recent = survivors;
    }

    fn set_dirty(&mut self, id: u64, dirty: bool, cx: &mut Context<Self>) {
        if let Some(ix) = self.index_of(id) {
            if self.tabs[ix].dirty != dirty {
                self.tabs[ix].dirty = dirty;
                cx.notify();
            }
        }
    }

    // ── external changes ───────────────────────────────────────────────────

    /// Compares the file on disk with what we last saw. Clean tabs reload in
    /// place (keeping their position); tabs with unsaved edits are flagged.
    fn check_disk(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = self.index_of(id) else { return };
        let tab = &self.tabs[ix];
        if !tab.is_live() {
            return; // cold tabs read the current file when shown anyway
        }
        let (path, known) = (tab.path.clone(), tab.stamp);
        cx.spawn_in(window, async move |this, cx| {
            let now = cx.background_executor().spawn(async move { doc::stamp(&path) }).await;
            this.update(cx, |this, cx| this.on_disk_state(id, known, now, cx)).ok();
        })
        .detach();
    }

    fn on_disk_state(&mut self, id: u64, known: Option<DiskStamp>, now: Option<DiskStamp>, cx: &mut Context<Self>) {
        let Some(ix) = self.index_of(id) else { return };
        // Ignore stale answers (we saved or reloaded in the meantime).
        if now == known || self.tabs[ix].stamp != known || !self.tabs[ix].is_live() {
            return;
        }
        // Appended to (a log being written): index just the new part and follow it.
        let viewing = matches!(self.tabs[ix].state, TabState::Viewing { .. });
        if let (Some(stamp), Some(old), true, false) = (now, known, viewing, self.tabs[ix].dirty) {
            if stamp.len() > old.len() {
                self.tail(id, stamp, cx);
                return;
            }
        }
        let tab = &mut self.tabs[ix];
        match now {
            None => tab.conflict = Some("deleted on disk"),
            Some(_) if tab.dirty => tab.conflict = Some("changed on disk"),
            Some(_) => {
                tab.top_line = tab.current_line(cx);
                tab.state = TabState::Cold; // `render` reloads it
                self.recent.retain(|&x| x != id);
                self.refresh_meta(id, cx);
            }
        }
        cx.notify();
    }

    fn tail(&mut self, id: u64, stamp: DiskStamp, cx: &mut Context<Self>) {
        let Some(ix) = self.index_of(id) else { return };
        let TabState::Viewing { viewer, .. } = &self.tabs[ix].state else { return };
        let (viewer, known) = (viewer.clone(), self.tabs[ix].stamp);
        let doc = viewer.read(cx).doc().clone();
        let path = self.tabs[ix].path.clone();
        let format = self.tabs[ix].format;
        let utf8 = format.encoding == encoding_rs::UTF_8 && !format.bom && !doc.lossy;
        cx.spawn(async move |this, cx| {
            let grown = cx
                .background_executor()
                .spawn(async move { doc::appended(&path, &doc, stamp.len() as usize, utf8) })
                .await;
            this.update(cx, |this, cx| {
                let Some(ix) = this.index_of(id) else { return };
                if this.tabs[ix].stamp != known || this.tabs[ix].dirty {
                    return; // something else happened meanwhile
                }
                match grown {
                    Some(grown) => {
                        viewer.update(cx, |viewer, cx| viewer.replace_doc(Arc::new(grown), cx));
                        this.tabs[ix].stamp = Some(stamp);
                        this.refresh_meta(id, cx);
                    }
                    None => {
                        // Rewritten rather than appended: reload, keeping the position.
                        let tab = &mut this.tabs[ix];
                        tab.top_line = tab.current_line(cx);
                        tab.state = TabState::Cold;
                        this.recent.retain(|&x| x != id);
                        this.refresh_meta(id, cx);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    // ── editing & saving ───────────────────────────────────────────────────

    /// Switches the tab between the viewer and the full editor.
    fn toggle_edit(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let id = self.tabs[ix].id;
        // Leaving a note's editor saves it, as Notes would.
        if self.tabs[ix].note && self.tabs[ix].dirty && matches!(self.tabs[ix].state, TabState::Editing { .. }) {
            let _ = self.write_tab(id, false, cx);
        }
        let Some(ix) = self.index_of(id) else { return };
        match &self.tabs[ix].state {
            TabState::Viewing { viewer, .. } => {
                let (doc, top, at) =
                    viewer.update(cx, |viewer, cx| (viewer.doc().clone(), viewer.top_line(cx), viewer.take_edit_at()));
                // A double-click puts the cursor where you clicked; ⌘E keeps the reading position.
                let cursor = match at {
                    Some(pos) => {
                        let raw = doc.slice(doc.line_range(pos.line));
                        let before = String::from_utf8_lossy(&raw[..pos.col.min(raw.len())]);
                        Position::new(pos.line as u32, before.encode_utf16().count() as u32)
                    }
                    None => Position::new(top as u32, 0),
                };
                let refusal = if doc.len() > doc::MAX_EDIT_BYTES {
                    Some(format!("Editing is available for files up to {}.", doc::human_size(doc::MAX_EDIT_BYTES as u64)))
                } else if doc.lossy {
                    Some(format!(
                        "It contains bytes that can't be saved back exactly as {}, so editing is off to protect the file.",
                        self.tabs[ix].format.encoding.name()
                    ))
                } else {
                    None
                };
                if let Some(detail) = refusal {
                    let _ = window.prompt(PromptLevel::Info, "This file can't be edited in Leaf", Some(&detail), &["OK"], cx);
                    return;
                }
                let text = doc.text(0..doc.len()).into_owned();
                // The editor reparses the whole document on the main thread
                // after each pause; past 32 KB that lags typing, so big files
                // edit as plain text (the viewer still highlights them).
                let language = if doc.len() <= MAX_EDIT_HIGHLIGHT_BYTES {
                    doc::language_token(&self.tabs[ix].path)
                } else {
                    "text".into()
                };
                let tab_size = TabSize { tab_size: crate::text_index::TAB_WIDTH, hard_tabs: doc::indents_with_tabs(&doc) };
                let prose = crate::viewer::is_page_file(&self.tabs[ix].path);
                let editor = cx.new(|cx| {
                    let state = EditorState::new(window, cx).language(language).tab_size(tab_size);
                    let state = if prose {
                        state.line_number(false).soft_wrap(true).folding(false).indent_guides(false)
                    } else {
                        state
                    };
                    state.default_value(text)
                });
                let changes = cx.subscribe(&editor, move |this, _, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        this.set_dirty(id, true, cx);
                        this.schedule_autosave(id, cx);
                        this.schedule_recovery(id, cx);
                    }
                });
                // Keep the reader's place: the text reaches the editor on its first paint.
                let target = editor.clone();
                let keep_top = at.is_none().then_some(top);
                cx.on_next_frame(window, move |_, window, cx| {
                    target.update(cx, |state, cx| {
                        state.set_cursor_position(cursor, window, cx);
                        // ⌘E: the line that was at the top stays at the top.
                        if let (Some(top), Some(line_height)) = (keep_top, state.line_height()) {
                            let row = state.display_map().buffer_line_to_display_row(top);
                            let x = state.scroll_offset().x;
                            state.set_scroll_offset(point(x, -(line_height * row as f32)), cx);
                        }
                        state.focus(window, cx);
                    });
                });
                self.tabs[ix].state = TabState::Editing { editor, prose, doc, _changes: changes };
            }
            TabState::Editing { editor, .. } => {
                // The viewer opens at the line that was at the top of the editor.
                let top = editor_top_line(editor, cx);
                // Rebuild from the editor even when clean: edits may already be saved.
                let text = editor.read(cx).text().to_string();
                let doc = Arc::new(Document::new(Bytes::Owned(text.into_bytes()), false));
                self.tabs[ix].state = self.viewing(ix, doc, top, cx);
                self.focus_tab(ix, window, cx);
            }
            _ => {}
        }
        cx.notify();
    }

    /// Writes the tab to disk in its original encoding, BOM and line endings.
    /// Asks before replacing a file that changed on disk. Returns false if it
    /// was not saved (yet).
    fn save_tab(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(ix) = self.index_of(id) else { return false };
        if !self.tabs[ix].dirty {
            return true;
        }
        let result = if self.tabs[ix].conflict.is_some() { Err(WriteError::Conflict) } else { self.write_tab(id, false, cx) };
        match result {
            Ok(()) => true,
            Err(WriteError::Conflict) => {
                // Never silently replace someone else's change; ask first.
                let tab = &self.tabs[ix];
                let answer = window.prompt(
                    PromptLevel::Warning,
                    &format!("{} was {} since Leaf opened it.", tab.title, tab.conflict.unwrap_or("changed on disk")),
                    Some("Saving replaces the version on disk with yours."),
                    &["Overwrite", "Cancel"],
                    cx,
                );
                cx.spawn_in(window, async move |this, cx| {
                    if answer.await == Ok(0) {
                        this.update_in(cx, |this, window, cx| {
                            if let Err(WriteError::Failed(detail)) = this.write_tab(id, true, cx) {
                                this.show_save_error(id, &detail, window, cx);
                            }
                        })
                        .ok();
                    }
                })
                .detach();
                false
            }
            Err(WriteError::Failed(detail)) => {
                self.show_save_error(id, &detail, window, cx);
                false
            }
        }
    }

    fn show_save_error(&self, id: u64, detail: &str, window: &mut Window, cx: &mut Context<Self>) {
        let title = self.index_of(id).map(|ix| format!("Could not save {}", self.tabs[ix].title)).unwrap_or_default();
        let _ = window.prompt(PromptLevel::Critical, &title, Some(detail), &["OK"], cx);
    }

    /// The tab's current text: the editor's, or the (edited) document's.
    fn tab_text(&self, ix: usize, cx: &App) -> Option<String> {
        match &self.tabs[ix].state {
            TabState::Editing { editor, .. } => Some(editor.read(cx).text().to_string()),
            TabState::Viewing { viewer, .. } => {
                let doc = viewer.read(cx).doc();
                Some(doc.text(0..doc.len()).into_owned())
            }
            _ => None,
        }
    }

    /// Writes the tab in its original encoding, BOM and line endings, without
    /// prompting. Unless `overwrite` is set, a file that changed on disk since
    /// we read it is left alone and flagged as a conflict (auto-save must never
    /// clobber an edit synced from another Mac). Notes are renamed after their
    /// first line.
    fn write_tab(&mut self, id: u64, overwrite: bool, cx: &mut Context<Self>) -> Result<(), WriteError> {
        let ix = self.index_of(id).ok_or_else(|| WriteError::Failed("The file was closed.".into()))?;
        if !self.tabs[ix].dirty {
            return Ok(());
        }
        let on_disk = doc::stamp(&self.tabs[ix].path);
        if !overwrite && self.tabs[ix].stamp.is_some() && on_disk != self.tabs[ix].stamp {
            self.tabs[ix].conflict = Some(if on_disk.is_some() { "changed on disk" } else { "deleted on disk" });
            cx.notify();
            return Err(WriteError::Conflict);
        }
        let text = self.tab_text(ix, cx).ok_or_else(|| WriteError::Failed("Nothing to save.".into()))?;
        let tab = &self.tabs[ix];
        let (bytes, unmappable) = encoding::encode(&text, tab.format);
        if unmappable {
            return Err(WriteError::Failed(format!(
                "Some characters can't be represented in {}. Remove them, or save a copy as UTF-8.",
                tab.format.encoding.name()
            )));
        }
        doc::write_atomic(&tab.path, &bytes).map_err(|err| WriteError::Failed(err.to_string()))?;
        recovery::discard(&tab.path);
        if tab.note {
            self.rename_note(ix, &text);
        }
        let tab = &mut self.tabs[ix];
        (tab.stamp, tab.conflict) = (doc::stamp(&tab.path), None);
        self.set_dirty(id, false, cx);
        self.refresh_meta(id, cx);
        self.schedule_session_save(cx);
        Ok(())
    }

    /// A board was changed (card moved, added, ticked): write it now, so other
    /// apps and agents see it. A file changed elsewhere in the meantime is
    /// not overwritten; the toolbar shows the conflict and ⌘S asks.
    fn save_board(&mut self, id: u64, cx: &mut Context<Self>) {
        self.set_dirty(id, true, cx);
        match self.write_tab(id, false, cx) {
            Ok(()) | Err(WriteError::Conflict) => {}
            Err(WriteError::Failed(err)) => {
                eprintln!("[leaf] could not save the board: {err}");
                self.schedule_recovery(id, cx);
            }
        }
    }

    /// Keeps a note's file name in step with its first line.
    fn rename_note(&mut self, ix: usize, text: &str) {
        if crate::board::is_board(text) {
            return; // a board's first line is its front matter
        }
        let tab = &mut self.tabs[ix];
        let Some(target) = notes::renamed_path(&tab.path, &notes::name_from_text(text)) else { return };
        if std::fs::rename(&tab.path, &target).is_ok() {
            tab.title = display_title(&target, true).into();
            tab.path = target;
        }
    }

    /// Copies unsaved text to the recovery folder a moment after typing stops,
    /// so a crash or a Dock quit loses nothing. (Notes save themselves.)
    fn schedule_recovery(&mut self, id: u64, cx: &mut Context<Self>) {
        let Some(ix) = self.index_of(id) else { return };
        if self.tabs[ix].note {
            return;
        }
        self.tabs[ix].recovery_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(2)).await;
            this.update(cx, |this, cx| this.write_recovery(id, cx)).ok();
        }));
    }

    fn write_recovery(&mut self, id: u64, cx: &App) {
        let Some(ix) = self.index_of(id) else { return };
        if !self.tabs[ix].dirty {
            return;
        }
        if let Some(text) = self.tab_text(ix, cx) {
            if let Err(err) = recovery::save(&self.tabs[ix].path, &text) {
                eprintln!("[leaf] could not write recovery copy: {err}");
            }
        }
    }

    /// Notes save themselves shortly after the last keystroke.
    fn schedule_autosave(&mut self, id: u64, cx: &mut Context<Self>) {
        let Some(ix) = self.index_of(id) else { return };
        if !self.tabs[ix].note {
            return;
        }
        self.tabs[ix].autosave = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(700)).await;
            this.update(cx, |this, cx| {
                if let Err(WriteError::Failed(err)) = this.write_tab(id, false, cx) {
                    eprintln!("[leaf] auto-save failed: {err}");
                }
            })
            .ok();
        }));
    }

    // ── closing & quitting ─────────────────────────────────────────────────

    fn close_tab(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = self.index_of(id) else { return };
        if self.tabs[ix].note && self.tabs[ix].dirty {
            let _ = self.write_tab(id, false, cx); // notes never ask
        }
        let Some(ix) = self.index_of(id) else { return };
        if !self.tabs[ix].dirty {
            self.remove_tab(id, window, cx);
            return;
        }
        let answer = window.prompt(
            PromptLevel::Warning,
            &format!("Save changes to {}?", self.tabs[ix].title),
            Some("Your changes will be lost if you don't save them."),
            &["Save", "Don't Save", "Cancel"],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            let Ok(choice) = answer.await else { return };
            this.update_in(cx, |this, window, cx| match choice {
                0 if this.save_tab(id, window, cx) => this.remove_tab(id, window, cx),
                1 => this.remove_tab(id, window, cx),
                _ => {}
            })
            .ok();
        })
        .detach();
    }

    fn remove_tab(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = self.index_of(id) else { return };
        // The row below in the sidebar takes its place (or the one above).
        let order = self.display_order();
        let pos = order.iter().position(|&o| o == ix).unwrap_or(0);
        let next = order.get(pos + 1).or(pos.checked_sub(1).and_then(|p| order.get(p))).map(|&o| self.tabs[o].id);
        let line = self.tabs[ix].current_line(cx);
        let tab = self.tabs.remove(ix);
        recovery::discard(&tab.path);
        let empty_note = tab.note && !tab.dirty && std::fs::metadata(&tab.path).is_ok_and(|m| m.len() == 0);
        if empty_note {
            let _ = std::fs::remove_file(&tab.path); // like Notes, empty notes don't stick around
        } else {
            self.closed.push((tab.path, line));
        }
        if self.closed.len() > MAX_CLOSED {
            self.closed.remove(0);
        }
        self.recent.retain(|&x| x != id);
        if self.active == Some(id) {
            match next {
                Some(next) => self.activate(next, window, cx),
                None => {
                    self.active = None;
                    window.focus(&self.focus, cx);
                }
            }
        }
        self.schedule_session_save(cx);
        cx.notify();
    }

    /// Saves the session and returns true if it's fine to quit now. With
    /// unsaved tabs it asks first and quits by itself if the user agrees.
    fn confirm_quit(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let notes: Vec<u64> = self.tabs.iter().filter(|t| t.note && t.dirty).map(|t| t.id).collect();
        for id in notes {
            let _ = self.write_tab(id, false, cx);
        }
        session::save(&self.session(cx));
        let dirty: Vec<u64> = self.tabs.iter().filter(|t| t.dirty).map(|t| t.id).collect();
        if dirty.is_empty() {
            return true;
        }
        let message = match dirty.len() {
            1 => "You have unsaved changes in 1 file.".to_string(),
            n => format!("You have unsaved changes in {n} files."),
        };
        let answer = window.prompt(
            PromptLevel::Warning,
            &message,
            Some("Save them before quitting?"),
            &["Save All", "Don't Save", "Cancel"],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            let Ok(choice) = answer.await else { return };
            this.update_in(cx, |this, window, cx| {
                let quit = match choice {
                    0 => dirty.iter().all(|&id| this.save_tab(id, window, cx)),
                    1 => {
                        for &id in &dirty {
                            if let Some(ix) = this.index_of(id) {
                                recovery::discard(&this.tabs[ix].path);
                            }
                        }
                        true
                    }
                    _ => false,
                };
                if quit {
                    cx.quit();
                }
            })
            .ok();
        })
        .detach();
        false
    }

    /// The file rows the sidebar shows right now, top to bottom.
    fn sidebar_rows(&self, cx: &App) -> Vec<SidebarItem> {
        self.sidebar_items(cx).into_iter().filter(|item| !matches!(item, SidebarItem::Header { .. })).collect()
    }

    fn is_active_row(&self, item: &SidebarItem) -> bool {
        match *item {
            SidebarItem::File { ix, .. } => self.active_index() == Some(ix),
            SidebarItem::Entry { folder, entry, .. } => {
                let path = self.folders.get(folder).and_then(|f| f.entries.get(entry)).map(|e| &e.path);
                path.is_some() && self.active_tab().map(|t| &t.path) == path
            }
            SidebarItem::Header { .. } => false,
        }
    }

    fn activate_row(&mut self, item: &SidebarItem, window: &mut Window, cx: &mut Context<Self>) {
        match *item {
            SidebarItem::File { ix, .. } => self.activate_index(ix, window, cx),
            SidebarItem::Entry { folder, entry, .. } => self.open_entry(folder, entry, false, window, cx),
            SidebarItem::Header { .. } => {}
        }
    }

    /// Next / previous file in sidebar order.
    fn cycle(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        let rows = self.sidebar_rows(cx);
        let n = rows.len() as isize;
        if n == 0 {
            return;
        }
        let pos = match rows.iter().position(|row| self.is_active_row(row)) {
            Some(pos) => pos as isize + delta,
            None if delta > 0 => 0,
            None => n - 1,
        };
        self.activate_row(&rows[pos.rem_euclid(n) as usize], window, cx);
    }

    // ── actions ────────────────────────────────────────────────────────────

    fn on_open(&mut self, _: &OpenFile, window: &mut Window, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: None,
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(paths))) = picked.await {
                this.update(cx, |this, cx| this.open_paths(paths, cx)).ok();
            }
        })
        .detach();
    }

    fn on_reopen_closed(&mut self, _: &ReopenClosed, _: &mut Window, cx: &mut Context<Self>) {
        while let Some((path, line)) = self.closed.pop() {
            if !path.is_file() || self.tabs.iter().any(|t| t.path == path) {
                continue;
            }
            if let Some(ix) = self.open_paths(vec![path], cx).and_then(|id| self.index_of(id)) {
                self.tabs[ix].top_line = line;
            }
            return;
        }
    }

    fn on_toggle_edit(&mut self, _: &ToggleEdit, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(ix) = self.active_index() {
            self.toggle_edit(ix, window, cx);
        }
    }

    fn on_save(&mut self, _: &Save, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(id) = self.active {
            self.save_tab(id, window, cx);
        }
    }

    fn on_close(&mut self, _: &CloseTab, window: &mut Window, cx: &mut Context<Self>) {
        match self.active {
            Some(id) => self.close_tab(id, window, cx),
            None => window.remove_window(),
        }
    }

    fn on_quit(&mut self, _: &Quit, window: &mut Window, cx: &mut Context<Self>) {
        if self.confirm_quit(window, cx) {
            cx.quit();
        }
    }

    fn on_next(&mut self, _: &NextTab, window: &mut Window, cx: &mut Context<Self>) {
        self.cycle(1, window, cx);
    }

    fn on_prev(&mut self, _: &PrevTab, window: &mut Window, cx: &mut Context<Self>) {
        self.cycle(-1, window, cx);
    }

    fn on_select_tab(&mut self, action: &SelectTab, window: &mut Window, cx: &mut Context<Self>) {
        let rows = self.sidebar_rows(cx);
        if let Some(row) = rows.get(action.0).or_else(|| (action.0 == usize::MAX).then(|| rows.last()).flatten()) {
            self.activate_row(row, window, cx);
        }
    }

    fn on_add_folder(&mut self, _: &AddFolder, window: &mut Window, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: true,
            prompt: Some("Add to Sidebar".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(paths))) = picked.await {
                this.update(cx, |this, cx| {
                    for path in paths {
                        this.watch_folder(path, cx);
                    }
                })
                .ok();
            }
        })
        .detach();
    }

    fn on_new_note(&mut self, _: &NewNote, window: &mut Window, cx: &mut Context<Self>) {
        match notes::create_new_note() {
            Ok(path) => {
                self.search.update(cx, |state, cx| state.set_value("", window, cx));
                if let Some(ix) = self.open_paths(vec![path], cx).and_then(|id| self.index_of(id)) {
                    self.tabs[ix].start_editing = true;
                }
            }
            Err(err) => {
                let _ = window.prompt(PromptLevel::Critical, "Could not create a note", Some(&err.to_string()), &["OK"], cx);
            }
        }
    }

    fn on_toggle_pin(&mut self, _: &TogglePin, _: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = self.active_index() else { return };
        let tab = &mut self.tabs[ix];
        tab.pinned = !tab.pinned;
        tab.in_folder &= !tab.pinned;
        self.schedule_session_save(cx);
        cx.notify();
    }

    fn on_daily_note(&mut self, _: &DailyNote, window: &mut Window, cx: &mut Context<Self>) {
        match notes::daily_note() {
            Ok(path) => {
                self.search.update(cx, |state, cx| state.set_value("", window, cx));
                self.open_paths(vec![path], cx);
            }
            Err(err) => {
                let _ = window.prompt(PromptLevel::Critical, "Could not open today's note", Some(&err.to_string()), &["OK"], cx);
            }
        }
    }

    fn on_reveal(&mut self, _: &RevealInFinder, _: &mut Window, _: &mut Context<Self>) {
        if let Some(tab) = self.active_tab() {
            let _ = std::process::Command::new("open").arg("-R").arg(&tab.path).spawn();
        }
    }

    fn on_copy_path(&mut self, _: &CopyPath, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(tab) = self.active_tab() {
            cx.write_to_clipboard(ClipboardItem::new_string(tab.path.display().to_string()));
        }
    }

    fn on_toggle_solid(&mut self, _: &ToggleSolidBackground, _: &mut Window, cx: &mut Context<Self>) {
        self.solid = !self.solid;
        self.schedule_session_save(cx);
        cx.notify();
    }

    /// Scrolls tab `id` to `line` (0-based), now or once it loads.
    fn go_to_line_in(&mut self, id: u64, line: usize, cx: &mut Context<Self>) {
        let Some(ix) = self.index_of(id) else { return };
        self.tabs[ix].top_line = line;
        if let TabState::Viewing { viewer, .. } = &self.tabs[ix].state {
            viewer.update(cx, |viewer, cx| viewer.go_to_line(line, cx));
        }
    }

    fn go_to_line_in_active(&mut self, line: usize, cx: &mut Context<Self>) {
        if let Some(id) = self.active {
            self.go_to_line_in(id, line, cx);
        }
    }

    fn on_new_board(&mut self, _: &NewBoard, window: &mut Window, cx: &mut Context<Self>) {
        match notes::create_board() {
            Ok(path) => {
                self.search.update(cx, |state, cx| state.set_value("", window, cx));
                self.open_paths(vec![path], cx);
            }
            Err(err) => {
                let _ = window.prompt(PromptLevel::Critical, "Could not create a board", Some(&err.to_string()), &["OK"], cx);
            }
        }
    }

    /// Compares the open file with the one viewed just before it.
    fn on_compare_previous(&mut self, _: &CompareWithPrevious, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(&previous) = self.recent.iter().find(|&&id| Some(id) != self.active) {
            self.compare_with(previous, cx);
        }
    }

    fn on_toggle_sidebar(&mut self, _: &ToggleSidebar, _: &mut Window, cx: &mut Context<Self>) {
        self.sidebar_open = !self.sidebar_open;
        cx.notify();
    }

    fn on_focus_search(&mut self, _: &FocusSearch, window: &mut Window, cx: &mut Context<Self>) {
        self.sidebar_open = true;
        self.search.update(cx, |state, cx| state.focus(window, cx));
        cx.notify();
    }

    // ── rendering ──────────────────────────────────────────────────────────

    /// An empty strip that drags the window, since the title bar is hidden.
    fn drag_area() -> Div {
        div().h_full().on_mouse_down(MouseButton::Left, |_, window, _| window.start_window_move())
    }

    fn sidebar_button(&self, cx: &mut Context<Self>) -> Button {
        let tooltip = if self.sidebar_open { "Hide Sidebar (⌥⌘S)" } else { "Show Sidebar (⌥⌘S)" };
        Button::new("toggle-sidebar")
            .ghost()
            .icon(IconName::PanelLeft)
            .tooltip(tooltip)
            .on_click(cx.listener(|this, _, window, cx| this.on_toggle_sidebar(&ToggleSidebar, window, cx)))
    }

    /// The sidebar's rows in display order: date-group headers and files,
    /// filtered by the search box. Cheap; recomputed every render.
    fn sidebar_items(&self, cx: &App) -> Vec<SidebarItem> {
        let query = self.search.read(cx).value().to_lowercase();
        let matches = |title: &str, folder: &str, meta: Option<&FileMeta>, path: &Path| {
            let snippet = meta.map(|m| m.snippet.as_str()).unwrap_or("");
            query.is_empty()
                || [title, folder, snippet].iter().any(|s| s.to_lowercase().contains(&query))
                || self.content_hit(path, cx).is_some()
        };
        let mut rows = RowGrouper::new();
        if let Some((f, folder)) = self.scope.and_then(|s| self.folders.get(s).map(|folder| (s, folder))) {
            let active_path = self.active_tab().map(|t| t.path.as_path());
            for (e, entry) in folder.entries.iter().enumerate() {
                if entry.meta.as_ref().is_some_and(|m| m.binary)
                    || !matches(&entry.title, &entry.subfolder, entry.meta.as_ref(), &entry.path)
                {
                    continue;
                }
                let selected = active_path == Some(entry.path.as_path());
                rows.push(entry.modified, selected, |separator| SidebarItem::Entry { folder: f, entry: e, separator });
            }
            return rows.items;
        }
        let order = self.display_order();
        let pinned_first = order.iter().filter(|&&ix| self.tabs[ix].pinned).chain(order.iter().filter(|&&ix| !self.tabs[ix].pinned));
        for &ix in pinned_first {
            let tab = &self.tabs[ix];
            if tab.in_folder || !matches(&tab.title, &tab.folder(), tab.meta.as_ref(), &tab.path) {
                continue;
            }
            let selected = Some(tab.id) == self.active;
            let item = |separator| SidebarItem::File { ix, separator };
            if tab.pinned {
                rows.push_in("Pinned".into(), selected, item);
            } else {
                rows.push(tab.modified(), selected, item);
            }
        }
        rows.items
    }

    fn render_sidebar_item(&self, item_ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let Some(item) = self.sidebar_items.get(item_ix).cloned() else { return div().into_any_element() };
        let now = chrono::Local::now();
        let date = |modified: Option<SystemTime>| modified.map(|m| file_list::row_date(file_list::local(m), now)).unwrap_or_default();
        match item {
            SidebarItem::Header { label, first } => div()
                .w_full()
                .px_5()
                .pt(if first { px(6.) } else { px(16.) })
                .pb_1()
                .text_base()
                .font_weight(FontWeight::SEMIBOLD)
                .child(label)
                .into_any_element(),
            SidebarItem::File { ix, separator } => {
                let Some(tab) = self.tabs.get(ix) else { return div().into_any_element() };
                let id = tab.id;
                let row = Row {
                    title: if tab.dirty { format!("● {}", tab.title) } else { tab.title.to_string() },
                    date: date(tab.modified()),
                    // During a content search, show the matching line instead of the first line.
                    snippet: match self.content_hit(&tab.path, cx) {
                        Some(line) => line.clone(),
                        None => tab.meta.as_ref().map(|m| m.snippet.clone()).unwrap_or_default(),
                    },
                    folder: tab.folder(),
                    selected: Some(id) == self.active,
                };
                let on_click = cx.listener(move |this, event: &ClickEvent, window, cx| {
                    if event.modifiers().alt {
                        this.compare_with(id, cx); // ⌥-click: compare with the open file
                    } else {
                        this.compare = None;
                        this.open_from_sidebar(id, window, cx);
                    }
                });
                let on_close = cx.listener(move |this, _: &ClickEvent, window, cx| {
                    cx.stop_propagation();
                    this.close_tab(id, window, cx);
                });
                self.render_row(("file", id as usize).into(), row, separator, on_click, Some(on_close), cx)
            }
            SidebarItem::Entry { folder, entry, separator } => {
                let Some(file) = self.folders.get(folder).and_then(|f| f.entries.get(entry)) else {
                    return div().into_any_element();
                };
                let row = Row {
                    title: file.title.to_string(),
                    date: date(file.modified),
                    snippet: match self.content_hit(&file.path, cx) {
                        Some(line) => line.clone(),
                        None => file.meta.as_ref().map(|m| m.snippet.clone()).unwrap_or_default(),
                    },
                    folder: file.subfolder.clone(),
                    selected: self.active_tab().is_some_and(|t| t.path == file.path),
                };
                let on_click = cx.listener(move |this, event: &ClickEvent, window, cx| {
                    this.open_entry(folder, entry, event.modifiers().alt, window, cx);
                });
                self.render_row(("entry", entry).into(), row, separator, on_click, None::<fn(&ClickEvent, &mut Window, &mut App)>, cx)
            }
        }
    }

    /// One Notes-style row: title, date and first line, folder.
    fn render_row(
        &self,
        id: ElementId,
        row: Row,
        separator: bool,
        on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
        on_close: Option<impl Fn(&ClickEvent, &mut Window, &mut App) + 'static>,
        cx: &App,
    ) -> AnyElement {
        let theme = cx.theme();
        let (muted, hover_bg, separator_color) = (theme.muted_foreground, theme.secondary, theme.border.opacity(0.45));
        let (selected_bg, selected_fg) = style::selection_row(theme.mode.is_dark());
        let row_group: SharedString = format!("row-{id}").into();
        let sub_color = if row.selected { selected_fg.opacity(0.75) } else { muted };
        // `list` doesn't stretch its items; give each one the full width.
        v_flex()
            .w_full()
            .px_2()
            .child(div().mx_3().h(px(1.)).when(separator, |line| line.bg(separator_color)))
            .child(
                v_flex()
                    .id(id.clone())
                    .group(row_group.clone())
                    .relative()
                    .gap_0p5()
                    .px_3()
                    .py(px(9.))
                    .rounded(px(10.))
                    .when(row.selected, |el| el.bg(selected_bg).text_color(selected_fg))
                    .when(!row.selected, |el| el.hover(move |style| style.bg(hover_bg)))
                    .on_click(on_click)
                    .child(div().pr_5().text_sm().font_weight(FontWeight::SEMIBOLD).truncate().child(row.title))
                    .child(
                        h_flex()
                            .gap_2()
                            .text_xs()
                            .min_w_0()
                            .when(!row.date.is_empty(), |el| el.child(div().flex_none().child(row.date)))
                            .child(div().min_w_0().truncate().text_color(sub_color).child(row.snippet)),
                    )
                    .child(
                        h_flex()
                            .gap_1p5()
                            .text_xs()
                            .text_color(sub_color)
                            .child(Icon::new(IconName::Folder).xsmall())
                            .child(div().truncate().child(row.folder)),
                    )
                    .when_some(on_close, |el, on_close| {
                        el.child(
                            div()
                                .id(ElementId::NamedChild(Arc::new(id), "close".into()))
                                .absolute()
                                .top_2()
                                .right_2()
                                .px_1()
                                .rounded_sm()
                                .text_xs()
                                .invisible()
                                .group_hover(row_group, |style| style.visible())
                                .hover(move |style| style.bg(hover_bg))
                                .child("✕")
                                .on_click(on_close),
                        )
                    }),
            )
            .into_any_element()
    }

    /// Pills under the search field: open files, each watched folder, and
    /// a button to add one. The shown folder's pill can remove it.
    fn render_scopes(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (selected_bg, selected_fg) = style::selection_row(theme.mode.is_dark());
        let (pill_bg, hover_bg, muted) = (theme.secondary.opacity(0.6), theme.secondary, theme.muted_foreground);
        let pill = move |id: ElementId, selected: bool| {
            h_flex()
                .id(id)
                .flex_none()
                .gap_1()
                .h_6()
                .px_2p5()
                .rounded_full()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .when(selected, |el| el.bg(selected_bg).text_color(selected_fg))
                .when(!selected, |el| el.bg(pill_bg).hover(move |style| style.bg(hover_bg)))
        };
        let open_count = format!("Open Files  {}", self.tabs.iter().filter(|t| !t.in_folder).count());
        h_flex()
            .id("scopes")
            .px_3()
            .pb_2()
            .gap_1p5()
            .overflow_x_scroll()
            .child(
                pill("scope-open".into(), self.scope.is_none())
                    .child(open_count)
                    .on_click(cx.listener(|this, _, _, cx| this.show_scope(None, cx))),
            )
            .children(self.folders.iter().enumerate().map(|(ix, folder)| {
                let selected = self.scope == Some(ix);
                pill(("scope", ix).into(), selected)
                    .child(Icon::new(IconName::Folder).xsmall())
                    .child(folder.name.clone())
                    .on_click(cx.listener(move |this, _, _, cx| this.show_scope(Some(ix), cx)))
                    .when(selected, |el| {
                        el.child(
                            div()
                                .id(("unwatch", ix))
                                .px_0p5()
                                .rounded_sm()
                                .opacity(0.7)
                                .hover(|style| style.opacity(1.))
                                .child("✕")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.unwatch_folder(ix, cx);
                                })),
                        )
                    })
            }))
            .child(
                pill("scope-add".into(), false)
                    .text_color(muted)
                    .child("+ Folder")
                    .on_click(cx.listener(|this, _, window, cx| this.on_add_folder(&AddFolder, window, cx))),
            )
    }

    fn render_sidebar(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        // Only rows on screen are built and laid out (gpui's `list`), so 500
        // open files cost about as much as 20.
        let items = self.sidebar_items(cx);
        if items != self.sidebar_items {
            let old = self.sidebar_list.item_count();
            self.sidebar_list.splice(0..old, items.len()); // keeps the scroll position
            self.sidebar_items = items;
        }
        let theme = cx.theme();
        let (muted, sidebar_bg, sidebar_border, search_bg) =
            (theme.muted_foreground, theme.sidebar, theme.sidebar_border, theme.input.opacity(0.55));
        let empty = self.sidebar_items.is_empty();
        let searching = !self.search.read(cx).value().is_empty();
        let folder = self.scope.and_then(|s| self.folders.get(s));
        let empty_text = match folder {
            _ if searching => "No Matches",
            Some(folder) if folder.scanning && folder.entries.is_empty() => "Loading…",
            Some(_) => "No Text Files",
            None => "No Open Files",
        };
        let truncated = folder.is_some_and(|f| f.truncated);

        v_flex()
            .w(px(SIDEBAR_WIDTH))
            .flex_none()
            .h_full()
            // Translucent over the window's blur, like a macOS sidebar.
            .bg(sidebar_bg.opacity(if self.solid { 1.0 } else { 0.78 }))
            .border_r_1()
            .border_color(sidebar_border)
            .child(
                h_flex()
                    .h(px(TOOLBAR_HEIGHT))
                    .flex_none()
                    .pr_2()
                    .child(Self::drag_area().w(px(TRAFFIC_LIGHTS_WIDTH)))
                    .child(Self::drag_area().flex_1())
                    .child(self.sidebar_button(cx)),
            )
            .child(
                // A pill-shaped search field, like the macOS toolbar search.
                div().px_3().pb_2().child(
                    h_flex().h_7().px_2().rounded_full().bg(search_bg).child(
                        Input::new(&self.search)
                            .small()
                            .appearance(false)
                            .prefix(Icon::new(IconName::Search).xsmall().text_color(muted)),
                    ),
                ),
            )
            .child(self.render_scopes(cx))
            .when(truncated, |sidebar| {
                let text = format!("Showing the first {} files.", folders::MAX_FILES);
                sidebar.child(div().px_5().pb_1().text_xs().text_color(muted).child(text))
            })
            .when(empty, |sidebar| sidebar.child(div().pt_10().w_full().text_center().text_color(muted).child(empty_text)))
            .child(
                list(
                    self.sidebar_list.clone(),
                    cx.processor(|this, ix: usize, _, cx| this.render_sidebar_item(ix, cx)),
                )
                .flex_1()
                .min_h_0()
                .pb_3(),
            )
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let tab = self.active_tab();
        let title = match &self.compare {
            Some(compare) => compare.title.clone(),
            None => tab.map(|t| t.title.clone()).unwrap_or_else(|| "Leaf".into()),
        };
        let comparing = self.compare.is_some();
        // Short like Notes' "92 notes": folder name plus file facts. The full
        // path is in the window title tooltip and the sidebar row.
        let subtitle = tab.map(|t| t.folder()).unwrap_or_else(|| format!("{} open", self.tabs.iter().filter(|t| !t.in_folder).count()));
        let editing = tab.is_some_and(|t| matches!(t.state, TabState::Editing { .. }));
        let viewer = tab.and_then(|t| match &t.state {
            TabState::Viewing { viewer, .. } => Some(viewer.clone()),
            _ => None,
        });
        let (details, warning) = self.file_details(cx);
        let subtitle = std::iter::once(subtitle).chain(details).collect::<Vec<_>>().join("  ·  ");
        let danger = cx.theme().danger;
        let capsule_bg = cx.theme().secondary.opacity(0.7);
        let page_toggle = viewer.as_ref().filter(|v| v.read(cx).can_toggle_page()).map(|v| {
            let showing_page = v.read(cx).page_kind().is_some();
            let (icon, tooltip) = if showing_page {
                (IconName::Code, "Show Source Lines (⇧⌘V)")
            } else {
                (IconName::BookOpen, "Show as Page (⇧⌘V)")
            };
            let viewer = v.clone();
            Button::new("page-toggle").ghost().icon(icon).tooltip(tooltip).on_click(move |_, _, cx| {
                viewer.update(cx, |viewer, cx| viewer.toggle_page(cx));
            })
        });

        h_flex()
            .h(px(TOOLBAR_HEIGHT))
            .flex_none()
            .pr_3()
            .gap_2()
            .when(!self.sidebar_open, |bar| {
                bar.child(Self::drag_area().w(px(TRAFFIC_LIGHTS_WIDTH))).child(self.sidebar_button(cx))
            })
            .child(
                v_flex()
                    .min_w_0()
                    .pl_4()
                    .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).truncate().child(title))
                    .child(
                        h_flex()
                            .gap_2()
                            .text_xs()
                            .min_w_0()
                            .when_some(warning, |row, warning| {
                                row.child(div().flex_none().text_color(danger).child(warning))
                            })
                            .child(div().text_color(muted).truncate().child(subtitle)),
                    ),
            )
            .child(Self::drag_area().flex_1())
            .child(
                h_flex().flex_none().p_0p5().rounded_full().bg(capsule_bg).child(
                    Button::new("new-note")
                        .ghost()
                        .icon(IconName::SquarePen)
                        .tooltip("New Note (⌘N)")
                        .on_click(cx.listener(|this, _, window, cx| this.on_new_note(&NewNote, window, cx))),
                ),
            )
            .when(comparing, |bar| {
                bar.child(
                    h_flex().flex_none().p_0p5().rounded_full().bg(capsule_bg).child(
                        Button::new("end-compare")
                            .ghost()
                            .icon(IconName::Check)
                            .label("Done")
                            .tooltip("Close the comparison")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.compare = None;
                                cx.notify();
                            })),
                    ),
                )
            })
            .when(!comparing && tab.is_some_and(|t| t.is_live()), |bar| {
                bar.child(
                    // Grouped in a capsule, like Notes' toolbar buttons.
                    h_flex()
                        .flex_none()
                        .gap_0p5()
                        .p_0p5()
                        .rounded_full()
                        .bg(capsule_bg)
                        .children(page_toggle)
                        .child(
                            Button::new("edit")
                                .ghost()
                                .icon(if editing { IconName::Check } else { IconName::Pencil })
                                .label(if editing { "Done" } else { "Edit" })
                                .tooltip("Edit (⌘E or double-click)")
                                .on_click(cx.listener(|this, _, window, cx| this.on_toggle_edit(&ToggleEdit, window, cx))),
                        ),
                )
            })
    }

    fn render_body(&self, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let centered = |text: SharedString| {
            div().size_full().flex().items_center().justify_center().text_color(muted).child(text).into_any_element()
        };
        if let Some(compare) = &self.compare {
            return match (&compare.state, &compare.message) {
                (Some(state), _) => Diff::new(state).line_number(true).syntax_highlight(true).soft_wrap(true).size_full().into_any_element(),
                (None, Some(message)) => centered(message.clone()),
                (None, None) => div().into_any_element(),
            };
        }
        let Some(tab) = self.active_tab() else {
            return v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .text_color(muted)
                .child(Icon::new(IconName::FileText).size_12().text_color(muted.opacity(0.5)))
                .child(div().text_lg().font_weight(FontWeight::SEMIBOLD).child("No File Open"))
                .child(div().text_sm().child("Drop files here, or press ⌘O"))
                .into_any_element();
        };
        match &tab.state {
            TabState::Viewing { viewer, .. } => {
                // Pages (Markdown, prose) get Notes' date line above the text.
                let prose = matches!(viewer.read(cx).page_kind(), Some(RichKind::Markdown | RichKind::Prose));
                let date = tab.modified().filter(|_| prose).map(|m| file_list::full_date(file_list::local(m)));
                v_flex()
                    .size_full()
                    .when_some(date, |page, date| {
                        page.child(div().flex_none().w_full().pt_4().pb_3().text_center().text_xs().text_color(muted.opacity(0.85)).child(date))
                    })
                    .child(div().flex_1().min_h_0().child(viewer.clone()))
                    .into_any_element()
            }
            TabState::Editing { editor, prose: true, .. } => div()
                .size_full()
                .pl_6()
                .pt_2()
                .child(
                    Editor::new(editor)
                        .bordered(false)
                        .appearance(false)
                        .h(relative(1.))
                        .font_family(cx.theme().font_family.clone())
                        .text_size(px(15.))
                        .line_height(relative(1.55)),
                )
                .into_any_element(),
            TabState::Editing { editor, .. } => Editor::new(editor).bordered(false).h(relative(1.)).into_any_element(),
            TabState::Message(message) => centered(message.clone()),
            TabState::Cold | TabState::Loading => div().size_full().into_any_element(),
        }
    }

    /// Line count, encoding and viewer state for the toolbar subtitle, plus a
    /// warning when the file changed on disk under unsaved edits.
    fn file_details(&self, cx: &App) -> (Vec<String>, Option<String>) {
        let Some(tab) = self.active_tab() else { return (Vec::new(), None) };
        let mut details = Vec::new();
        if let TabState::Viewing { viewer, .. } = &tab.state {
            if let Some(summary) = viewer.read(cx).board_summary() {
                details.push(summary);
            }
            let status = viewer.read(cx).status(cx);
            if !status.is_empty() {
                details.push(status);
            }
        }
        // While editing, the loaded document's numbers would be stale.
        if let (Some(doc), TabState::Viewing { .. }) = (tab.doc(cx), &tab.state) {
            let lines = doc.line_count();
            details.push(if lines == 1 { "1 line".into() } else { format!("{lines} lines") });
            details.push(doc::human_size(doc.len() as u64));
        }
        if tab.is_live() {
            let doc = tab.doc(cx).expect("live tabs have a document");
            let mut encoding = tab.format.label();
            if doc.lossy {
                encoding.push_str(" (lossy)");
            }
            details.push(encoding);
            if tab.format.crlf {
                details.push("CRLF".into());
            }
            if doc.mixed_eol {
                details.push("Mixed line endings".into());
            }
        }
        (details, tab.conflict.map(|c| format!("⚠ {c}")))
    }
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.load_active(window, cx);

        let title: SharedString = match self.active_tab() {
            Some(tab) if tab.dirty => format!("● {}", tab.title).into(),
            Some(tab) => tab.title.clone(),
            None => "Leaf".into(),
        };
        if title != self.title {
            window.set_window_title(&title);
            self.title = title;
        }

        if self.applied_solid != Some(self.solid) {
            window.set_background_appearance(if self.solid {
                WindowBackgroundAppearance::Opaque
            } else {
                WindowBackgroundAppearance::Blurred
            });
            self.applied_solid = Some(self.solid);
        }
        let palette = self.render_palette(cx);

        h_flex()
            .id("workspace")
            .key_context("Workspace")
            .relative()
            .on_action(cx.listener(Self::on_quick_open))
            .on_action(cx.listener(Self::on_go_to_heading))
            .on_action(cx.listener(Self::on_toggle_pin))
            .on_action(cx.listener(Self::on_daily_note))
            .on_action(cx.listener(Self::on_reveal))
            .on_action(cx.listener(Self::on_copy_path))
            .on_action(cx.listener(Self::on_toggle_solid))
            .on_action(cx.listener(Self::on_compare_commit))
            .track_focus(&self.focus)
            .size_full()
            .text_color(cx.theme().foreground)
            .on_action(cx.listener(Self::on_open))
            .on_action(cx.listener(Self::on_add_folder))
            .on_action(cx.listener(Self::on_reopen_closed))
            .on_action(cx.listener(Self::on_toggle_edit))
            .on_action(cx.listener(Self::on_save))
            .on_action(cx.listener(Self::on_close))
            .on_action(cx.listener(Self::on_quit))
            .on_action(cx.listener(Self::on_next))
            .on_action(cx.listener(Self::on_prev))
            .on_action(cx.listener(Self::on_select_tab))
            .on_action(cx.listener(Self::on_toggle_sidebar))
            .on_action(cx.listener(Self::on_new_note))
            .on_action(cx.listener(Self::on_new_board))
            .on_action(cx.listener(Self::on_compare_previous))
            .on_action(cx.listener(Self::on_focus_search))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                this.open_paths(paths.paths().to_vec(), cx);
            }))
            .when(self.sidebar_open, |this| this.child(self.render_sidebar(cx)))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .bg(cx.theme().background)
                    .child(self.render_toolbar(cx))
                    .child(div().flex_1().min_h_0().child(self.render_body(cx))),
            )
            .children(palette)
    }
}
