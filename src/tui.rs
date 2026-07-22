//! The interactive terminal UI.
//!
//! Layout (three panes, keyboard driven):
//!
//! ```text
//!  ┌ Folders ─────┬ Bookmarks ───────────┬ Preview ─────────┐
//!  │ ★ All        │ Rust Programming …    │  [ image ]       │
//!  │ ◌ Unfiled    │ The Rust Book         │                  │
//!  │ ▸ Bar        │ …                     │ title / url /    │
//!  │   ▸ Rust     │                       │ tags / desc      │
//!  │ #rust  (3)   │                       │                  │
//!  └──────────────┴───────────────────────┴──────────────────┘
//!  status / input line
//! ```
//!
//! Network scraping runs on background threads so the UI never blocks; results
//! are applied on the main thread (the sqlite connection stays single-threaded).

use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Duration;

use anyhow::{Context, Result};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap};
use ratatui::Frame;
use ratatui_image::picker::Picker;
use ratatui_image::protocol::StatefulProtocol;
use ratatui_image::{Resize, StatefulImage};
use tui_input::backend::crossterm::EventHandler;
use tui_input::Input;

use crate::config;
use crate::db::normalize_tag;
use crate::model::{Bookmark, FolderNode};
use crate::sanitize;
use crate::scrape;
use crate::store::Store;

/// Entry point: set up the terminal, run the loop, restore on exit.
pub fn run() -> Result<()> {
    // If linkding is selected but not yet configured, fall back to local sqlite
    // so the app still opens; the user can press `S` to set the API key.
    let (db, hint): (Box<dyn Store>, Option<String>) = match crate::store::open() {
        Ok(s) => (s, None),
        Err(e) => (
            Box::new(crate::db::Db::open(&config::db_path()?)?),
            Some(format!("{e:#} — press S to set the API key")),
        ),
    };
    let image_dir = config::image_dir()?;

    // Restore the terminal even if we panic, so an unexpected crash never
    // leaves the user with a garbled raw-mode shell.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        ratatui::restore();
        default_hook(info);
    }));

    let mut terminal = ratatui::init();
    // Query the terminal for graphics support; fall back to unicode half-blocks
    // (works over SSH / in dumb terminals) so the app always runs.
    let picker = Picker::from_query_stdio().unwrap_or_else(|_| Picker::halfblocks());

    let mut app = App::new(db, image_dir, picker);
    app.reload_sidebar();
    app.reload_bookmarks();
    if let Some(hint) = hint {
        app.status = hint;
    }

    let res = app.event_loop(&mut terminal);
    ratatui::restore();
    res
}

/// Which pane has keyboard focus.
#[derive(PartialEq, Eq, Clone, Copy)]
enum Focus {
    Sidebar,
    List,
}

/// Modal input flavours.
#[derive(Clone)]
enum InputKind {
    AddUrl,
    NewFolder,
    RenameFolder(i64),
    /// Rename a tag everywhere (merges if the new name already exists).
    RenameTag(String),
    EditTags(i64),
    /// Add tags to several bookmarks at once (bulk selection).
    AddTagsMany(Vec<i64>),
    /// Move one or more bookmarks to a folder path.
    MoveBookmarks(Vec<i64>),
    Search,
    /// linkding settings wizard: enter the server URL, then the API token.
    SettingsUrl,
    SettingsToken(String),
}

enum Mode {
    Normal,
    Input(InputKind),
    Confirm(PendingDelete),
    Help,
}

/// A destructive action awaiting y/n confirmation.
enum PendingDelete {
    Bookmark(i64),
    /// Every bookmark in the bulk selection.
    Many(Vec<i64>),
    Folder(i64),
}

/// Enough of a deleted bookmark to recreate it for undo.
#[derive(Clone)]
struct DeletedBookmark {
    url: String,
    title: String,
    description: String,
    tags: Vec<String>,
    folder_path: Option<Vec<String>>,
}

/// A row in the left sidebar.
#[derive(Clone)]
enum Sidebar {
    All,
    Unfiled,
    Folder(FolderNode),
    Tag(String, i64),
}

/// A finished background scrape job.
struct JobDone {
    generation: u64,
    bookmark_id: i64,
    title: Option<String>,
    description: String,
    image: Option<String>,
    error: Option<String>,
    /// Only cache the image; do not touch title/description (used for the
    /// backend's own preview thumbnails).
    image_only: bool,
}

struct App {
    db: Box<dyn Store>,
    image_dir: std::path::PathBuf,
    picker: Picker,

    sidebar: Vec<Sidebar>,
    bookmarks: Vec<Bookmark>,
    sidebar_state: ListState,
    list_state: ListState,
    focus: Focus,
    mode: Mode,
    input: Input,
    status: String,

    // Currently-decoded preview: (bookmark id, protocol).
    preview: Option<(i64, StatefulProtocol)>,

    jobs_tx: Sender<JobDone>,
    jobs_rx: Receiver<JobDone>,
    pending_jobs: usize,
    generation: u64,
    /// Bookmark ids we have already kicked off an auto-preview fetch for, so we
    /// don't re-request on every selection change.
    preview_requested: std::collections::HashSet<i64>,
    /// Bulk selection (Space-marked bookmarks); empty means "act on the row
    /// under the cursor".
    marked: std::collections::HashSet<i64>,
    /// Last deleted bookmarks, restorable with `u`.
    undo: Option<Vec<DeletedBookmark>>,

    should_quit: bool,
}

impl App {
    fn new(db: Box<dyn Store>, image_dir: std::path::PathBuf, picker: Picker) -> Self {
        let (jobs_tx, jobs_rx) = mpsc::channel();
        let mut sidebar_state = ListState::default();
        sidebar_state.select(Some(0));
        Self {
            db,
            image_dir,
            picker,
            sidebar: Vec::new(),
            bookmarks: Vec::new(),
            sidebar_state,
            list_state: ListState::default(),
            focus: Focus::Sidebar,
            mode: Mode::Normal,
            input: Input::default(),
            status: "? for help · q to quit".into(),
            preview: None,
            jobs_tx,
            jobs_rx,
            pending_jobs: 0,
            generation: 0,
            preview_requested: std::collections::HashSet::new(),
            marked: std::collections::HashSet::new(),
            undo: None,
            should_quit: false,
        }
    }

    /// Bookmarks a bulk action applies to: the marked set if any, else the row
    /// under the cursor.
    fn target_ids(&self) -> Vec<i64> {
        if !self.marked.is_empty() {
            return self.marked.iter().copied().collect();
        }
        self.selected_bookmark().map(|b| b.id).into_iter().collect()
    }

    // ---- data loading --------------------------------------------------

    fn reload_sidebar(&mut self) {
        let mut items = vec![Sidebar::All, Sidebar::Unfiled];
        match self.db.folder_tree() {
            Ok(tree) => items.extend(tree.into_iter().map(Sidebar::Folder)),
            Err(e) => self.status = format!("backend error: {e:#}"),
        }
        match self.db.all_tags() {
            Ok(tags) => items.extend(tags.into_iter().map(|(n, c)| Sidebar::Tag(n, c))),
            Err(e) => self.status = format!("backend error: {e:#}"),
        }
        self.sidebar = items;
        let sel = self
            .sidebar_state
            .selected()
            .unwrap_or(0)
            .min(self.sidebar.len().saturating_sub(1));
        self.sidebar_state.select(Some(sel));
    }

    fn reload_bookmarks(&mut self) {
        let selected = self.sidebar_state.selected().unwrap_or(0);
        let result = match self.sidebar.get(selected) {
            Some(Sidebar::All) | None => self.db.all_bookmarks(),
            Some(Sidebar::Unfiled) => self.db.bookmarks_in_folder(None),
            Some(Sidebar::Folder(node)) => self.db.bookmarks_in_folder(Some(node.folder.id)),
            Some(Sidebar::Tag(name, _)) => self.db.bookmarks_with_tag(name),
        };
        self.bookmarks = match result {
            Ok(b) => b,
            Err(e) => {
                self.status = format!("backend error: {e:#}");
                Vec::new()
            }
        };
        let sel = if self.bookmarks.is_empty() {
            None
        } else {
            Some(
                self.list_state
                    .selected()
                    .unwrap_or(0)
                    .min(self.bookmarks.len() - 1),
            )
        };
        self.list_state.select(sel);
        self.sync_preview();
    }

    /// Run a search and show the results in the list.
    fn run_search(&mut self, query: &str) {
        match self.db.search(query) {
            Ok(hits) => {
                self.bookmarks = hits;
                self.status = format!("search: {query}  ({} hits)", self.bookmarks.len());
            }
            Err(e) => {
                self.bookmarks = Vec::new();
                self.status = format!("search failed: {e:#}");
            }
        }
        self.list_state
            .select((!self.bookmarks.is_empty()).then_some(0));
        self.focus = Focus::List;
        self.sync_preview();
    }

    fn selected_bookmark(&self) -> Option<&Bookmark> {
        self.list_state
            .selected()
            .and_then(|i| self.bookmarks.get(i))
    }

    fn selected_folder_id(&self) -> Option<i64> {
        match self.sidebar.get(self.sidebar_state.selected().unwrap_or(0)) {
            Some(Sidebar::Folder(node)) => Some(node.folder.id),
            _ => None,
        }
    }

    /// Decode the preview image for the currently-selected bookmark, if any.
    fn sync_preview(&mut self) {
        // Extract owned data so we can then mutate `self.preview`.
        let selected = self
            .selected_bookmark()
            .map(|b| (b.id, b.image_path.clone()));
        let Some((id, image_path)) = selected else {
            self.preview = None;
            return;
        };
        // Already loaded for this bookmark?
        if self.preview.as_ref().map(|(pid, _)| *pid) == Some(id) {
            return;
        }
        self.preview = None;
        let Some(name) = image_path else {
            // No local thumbnail yet: ask the backend for a ready-made preview
            // (e.g. one linkding already scraped) and cache it in the background.
            self.request_auto_preview(id);
            return;
        };
        let path = self.image_dir.join(name);
        if let Ok(dynimg) = image::ImageReader::open(&path)
            .and_then(|r| r.with_guessed_format())
            .map_err(anyhow::Error::from)
            .and_then(|r| r.decode().map_err(anyhow::Error::from))
        {
            let proto = self.picker.new_resize_protocol(dynimg);
            self.preview = Some((id, proto));
        }
    }

    // ---- background scraping ------------------------------------------

    fn spawn_scrape(&mut self, bookmark_id: i64, url: String) {
        let tx = self.jobs_tx.clone();
        let image_dir = self.image_dir.clone();
        let generation = self.generation;
        self.pending_jobs += 1;
        std::thread::spawn(move || {
            let done = match scrape::fetch_metadata(&url) {
                Ok(meta) => {
                    let image = meta
                        .image_url
                        .and_then(|img| scrape::cache_image(&img, &image_dir).ok());
                    JobDone {
                        generation,
                        bookmark_id,
                        title: (!meta.title.is_empty()).then_some(meta.title),
                        description: meta.description,
                        image,
                        error: None,
                        image_only: false,
                    }
                }
                Err(e) => JobDone {
                    generation,
                    bookmark_id,
                    title: None,
                    description: String::new(),
                    image: None,
                    error: Some(format!("{e:#}")),
                    image_only: false,
                },
            };
            let _ = tx.send(done);
        });
    }

    /// If the current bookmark has no local thumbnail, ask the backend for a
    /// ready-made preview URL and cache it in the background (once per id).
    fn request_auto_preview(&mut self, bookmark_id: i64) {
        if self.preview_requested.contains(&bookmark_id) {
            return;
        }
        let url = match self.db.preview_url(bookmark_id) {
            Ok(Some(u)) => u,
            _ => return,
        };
        self.preview_requested.insert(bookmark_id);
        let tx = self.jobs_tx.clone();
        let image_dir = self.image_dir.clone();
        let trusted = self.db.trusted_image_host();
        let generation = self.generation;
        self.pending_jobs += 1;
        std::thread::spawn(move || {
            // The internal-host guard is relaxed only for the configured
            // server's own host; anything else is still fully guarded.
            let image = scrape::cache_image_scoped(&url, &image_dir, trusted.as_deref()).ok();
            let _ = tx.send(JobDone {
                generation,
                bookmark_id,
                title: None,
                description: String::new(),
                image,
                error: None,
                image_only: true,
            });
        });
    }

    fn drain_jobs(&mut self) {
        let done: Vec<JobDone> = self.jobs_rx.try_iter().collect();
        for job in done {
            self.pending_jobs = self.pending_jobs.saturating_sub(1);
            if job.generation != self.generation {
                continue;
            }
            if let Some(err) = job.error {
                self.status = format!("scrape failed: {err}");
                continue;
            }
            if job.image_only {
                // Backend preview: only cache the thumbnail, leave metadata alone.
                if let Some(img) = &job.image {
                    let _ = self.db.set_image(job.bookmark_id, Some(img));
                }
            } else if let Some(existing) = self.db.get_bookmark(job.bookmark_id).ok().flatten() {
                let title = job.title.unwrap_or(existing.title);
                let _ = self
                    .db
                    .update_meta(job.bookmark_id, &title, &job.description);
                if let Some(img) = &job.image {
                    let _ = self.db.set_image(job.bookmark_id, Some(img));
                }
            }
            if !job.image_only {
                self.status = "scrape complete".into();
            }
            // Force preview refresh if this is the selected bookmark.
            if self.selected_bookmark().map(|b| b.id) == Some(job.bookmark_id) {
                self.preview = None;
            }
        }
        self.reload_bookmarks_preserve();
    }

    /// Reload the current bookmark list without moving the selection.
    fn reload_bookmarks_preserve(&mut self) {
        let sel = self.list_state.selected();
        self.reload_bookmarks();
        if let Some(sel) = sel {
            if sel < self.bookmarks.len() {
                self.list_state.select(Some(sel));
            }
        }
    }

    // ---- event loop ----------------------------------------------------

    fn event_loop(&mut self, terminal: &mut ratatui::DefaultTerminal) -> Result<()> {
        while !self.should_quit {
            terminal.draw(|f| self.draw(f))?;

            if self.pending_jobs > 0 {
                self.drain_jobs();
            }

            if event::poll(Duration::from_millis(120))? {
                match event::read()? {
                    Event::Key(key) if key.kind == KeyEventKind::Press => self.on_key(key),
                    _ => {}
                }
            }
        }
        Ok(())
    }

    fn on_key(&mut self, key: KeyEvent) {
        match &self.mode {
            Mode::Normal => self.on_key_normal(key),
            Mode::Input(_) => self.on_key_input(key),
            Mode::Confirm(_) => self.on_key_confirm(key),
            Mode::Help => {
                self.mode = Mode::Normal;
            }
        }
    }

    fn on_key_normal(&mut self, key: KeyEvent) {
        // Ctrl-C always quits.
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.should_quit = true;
            return;
        }
        match key.code {
            KeyCode::Char('q') => self.should_quit = true,
            KeyCode::Char('?') => self.mode = Mode::Help,
            KeyCode::Tab | KeyCode::Char('h') | KeyCode::Char('l') => self.toggle_focus(),
            KeyCode::Left => self.focus = Focus::Sidebar,
            KeyCode::Right => self.focus = Focus::List,
            KeyCode::Char('j') | KeyCode::Down => self.move_selection(1),
            KeyCode::Char('k') | KeyCode::Up => self.move_selection(-1),
            KeyCode::Char('g') => self.jump(true),
            KeyCode::Char('G') => self.jump(false),
            KeyCode::Enter => self.on_enter(),
            KeyCode::Char('o') => self.open_selected(),
            KeyCode::Char('a') => self.begin_input(InputKind::AddUrl, ""),
            KeyCode::Char('/') => self.begin_input(InputKind::Search, ""),
            KeyCode::Char('n') => self.begin_input(InputKind::NewFolder, ""),
            KeyCode::Char(' ') => self.toggle_mark(),
            KeyCode::Char('u') => self.undo_delete(),
            KeyCode::F(5) => self.refresh_backend(),
            KeyCode::Char('e') => {
                if self.marked.is_empty() {
                    if let Some(bm) = self.selected_bookmark() {
                        let tags = bm.tags.join(" ");
                        let id = bm.id;
                        self.begin_input(InputKind::EditTags(id), &tags);
                    }
                } else {
                    // Tag sets differ across a selection, so bulk means "add".
                    let ids = self.target_ids();
                    self.begin_input(InputKind::AddTagsMany(ids), "");
                }
            }
            KeyCode::Char('m') => {
                let ids = self.target_ids();
                if !ids.is_empty() {
                    self.begin_input(InputKind::MoveBookmarks(ids), "");
                }
            }
            KeyCode::Char('R') => {
                // Rename whatever is selected in the sidebar: folder or tag.
                match self.sidebar.get(self.sidebar_state.selected().unwrap_or(0)) {
                    Some(Sidebar::Folder(n)) => {
                        let (id, name) = (n.folder.id, n.folder.name.clone());
                        self.begin_input(InputKind::RenameFolder(id), &name);
                    }
                    Some(Sidebar::Tag(name, _)) => {
                        let name = name.clone();
                        self.begin_input(InputKind::RenameTag(name.clone()), &name);
                    }
                    _ => {}
                }
            }
            KeyCode::Char('r') => self.refresh_selected(),
            KeyCode::Char('d') => self.begin_delete(),
            KeyCode::Char('S') => {
                // Settings: point bkmk at a linkding server (URL then token).
                let url = crate::config::load_settings()
                    .linkding_url
                    .unwrap_or_default();
                self.begin_input(InputKind::SettingsUrl, &url);
            }
            KeyCode::Esc => {
                // Clear the bulk selection, then reset the status line.
                self.marked.clear();
                self.status = "? for help · q to quit".into();
            }
            _ => {}
        }
    }

    fn on_key_input(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc => {
                self.mode = Mode::Normal;
                self.input.reset();
            }
            KeyCode::Enter => self.submit_input(),
            _ => {
                self.input.handle_event(&Event::Key(key));
            }
        }
    }

    fn on_key_confirm(&mut self, key: KeyEvent) {
        let confirmed = matches!(key.code, KeyCode::Char('y') | KeyCode::Char('Y'));
        // Take an owned copy of the pending action so we can mutate `self`.
        let action = match &self.mode {
            Mode::Confirm(PendingDelete::Bookmark(id)) => Some(PendingDelete::Bookmark(*id)),
            Mode::Confirm(PendingDelete::Many(ids)) => Some(PendingDelete::Many(ids.clone())),
            Mode::Confirm(PendingDelete::Folder(id)) => Some(PendingDelete::Folder(*id)),
            _ => None,
        };
        if let Some(action) = action {
            if confirmed {
                match action {
                    PendingDelete::Bookmark(id) => {
                        match self.snapshot(&[id]).and_then(|items| {
                            self.db.delete_bookmark(id)?;
                            Ok(items)
                        }) {
                            Ok(items) => {
                                self.undo = Some(items);
                                self.marked.remove(&id);
                                self.status = "bookmark deleted · u to undo".into();
                                self.reload_bookmarks_preserve();
                            }
                            Err(e) => self.status = format!("delete failed: {e:#}"),
                        }
                    }
                    PendingDelete::Many(ids) => {
                        let snapshots = match self.snapshot(&ids) {
                            Ok(items) => items,
                            Err(e) => {
                                self.status = format!("delete failed before starting: {e:#}");
                                self.mode = Mode::Normal;
                                return;
                            }
                        };
                        let mut n = 0;
                        let mut failed = 0;
                        let mut deleted = Vec::new();
                        for id in &ids {
                            if self.db.delete_bookmark(*id).is_ok() {
                                n += 1;
                                if let Some(item) = snapshots.get(n + failed - 1) {
                                    deleted.push(item.clone());
                                }
                            } else {
                                failed += 1;
                            }
                            self.marked.remove(id);
                        }
                        self.undo = (!deleted.is_empty()).then_some(deleted);
                        self.status = format!("deleted {n}; {failed} failed · u to undo");
                        self.reload_sidebar();
                        self.reload_bookmarks();
                    }
                    PendingDelete::Folder(id) => match self.db.delete_folder(id) {
                        Ok(()) => {
                            self.status = "folder deleted".into();
                            self.reload_sidebar();
                            self.reload_bookmarks();
                        }
                        Err(e) => self.status = format!("delete failed: {e:#}"),
                    },
                }
            } else {
                self.status = "cancelled".into();
            }
        }
        self.mode = Mode::Normal;
    }

    // ---- actions -------------------------------------------------------

    fn toggle_focus(&mut self) {
        self.focus = match self.focus {
            Focus::Sidebar => Focus::List,
            Focus::List => Focus::Sidebar,
        };
    }

    fn move_selection(&mut self, delta: isize) {
        match self.focus {
            Focus::Sidebar => {
                step(&mut self.sidebar_state, self.sidebar.len(), delta);
                self.reload_bookmarks();
            }
            Focus::List => {
                step(&mut self.list_state, self.bookmarks.len(), delta);
                self.sync_preview();
            }
        }
    }

    fn jump(&mut self, top: bool) {
        let (state, len) = match self.focus {
            Focus::Sidebar => (&mut self.sidebar_state, self.sidebar.len()),
            Focus::List => (&mut self.list_state, self.bookmarks.len()),
        };
        if len == 0 {
            return;
        }
        state.select(Some(if top { 0 } else { len - 1 }));
        match self.focus {
            Focus::Sidebar => self.reload_bookmarks(),
            Focus::List => self.sync_preview(),
        }
    }

    fn on_enter(&mut self) {
        match self.focus {
            Focus::Sidebar => {
                self.focus = Focus::List;
            }
            Focus::List => self.open_selected(),
        }
    }

    fn open_selected(&mut self) {
        if let Some(bm) = self.selected_bookmark() {
            let url = bm.url.clone();
            match open::that_detached(&url) {
                Ok(_) => self.status = format!("opening {url}"),
                Err(e) => self.status = format!("could not open: {e}"),
            }
        }
    }

    fn refresh_selected(&mut self) {
        if let Some(bm) = self.selected_bookmark() {
            let (id, url) = (bm.id, bm.url.clone());
            self.status = "scraping…".into();
            self.spawn_scrape(id, url);
        }
    }

    fn begin_delete(&mut self) {
        match self.focus {
            Focus::List if !self.marked.is_empty() => {
                let ids = self.target_ids();
                self.status = format!("delete {} selected bookmark(s)?  y/n", ids.len());
                self.mode = Mode::Confirm(PendingDelete::Many(ids));
            }
            Focus::List => {
                if let Some((id, label)) = self
                    .selected_bookmark()
                    .map(|b| (b.id, b.label().to_string()))
                {
                    self.status = format!("delete \"{}\"?  y/n", trunc(&label, 40));
                    self.mode = Mode::Confirm(PendingDelete::Bookmark(id));
                }
            }
            Focus::Sidebar => {
                if let Some(id) = self.selected_folder_id() {
                    self.status = "delete folder (bookmarks kept)?  y/n".into();
                    self.mode = Mode::Confirm(PendingDelete::Folder(id));
                }
            }
        }
    }

    /// Toggle the bulk-selection mark on the bookmark under the cursor.
    fn toggle_mark(&mut self) {
        let Some(id) = self.selected_bookmark().map(|b| b.id) else {
            return;
        };
        if !self.marked.remove(&id) {
            self.marked.insert(id);
        }
        self.status = if self.marked.is_empty() {
            "selection cleared".into()
        } else {
            format!(
                "{} selected · d/m/e act on all · Esc clears",
                self.marked.len()
            )
        };
        self.move_selection(1);
    }

    /// Re-read everything from the backend (picks up changes made in the
    /// browser extension or on mobile when using linkding).
    fn refresh_backend(&mut self) {
        match self.db.refresh() {
            Ok(()) => {
                self.preview_requested.clear();
                self.status = "refreshed from backend".into();
                self.reload_sidebar();
                self.reload_bookmarks();
            }
            Err(e) => self.status = format!("refresh failed: {e:#}"),
        }
    }

    /// Restore the most recently deleted bookmarks.
    fn undo_delete(&mut self) {
        let Some(items) = self.undo.take() else {
            self.status = "nothing to undo".into();
            return;
        };
        let mut restored = 0;
        for it in &items {
            let folder_id = match &it.folder_path {
                Some(path) => match self.db.folder_for_path(path) {
                    Ok(id) => id,
                    Err(e) => {
                        self.status = format!("undo failed resolving folder: {e:#}");
                        continue;
                    }
                },
                None => None,
            };
            match self
                .db
                .upsert_bookmark(folder_id, &it.url, &it.title, &it.description)
            {
                Ok((id, _)) => {
                    if !it.tags.is_empty() {
                        if let Err(e) = self.db.set_tags(id, &it.tags) {
                            self.status = format!("restored bookmark but tags failed: {e:#}");
                            continue;
                        }
                    }
                    restored += 1;
                }
                Err(e) => self.status = format!("undo failed: {e:#}"),
            }
        }
        if restored > 0 {
            self.status = format!("restored {restored} bookmark(s)");
        }
        self.reload_sidebar();
        self.reload_bookmarks();
    }

    /// Snapshot bookmarks so a delete can be undone.
    fn snapshot(&self, ids: &[i64]) -> anyhow::Result<Vec<DeletedBookmark>> {
        ids.iter()
            .map(|id| {
                let b = self
                    .db
                    .get_bookmark(*id)?
                    .context("bookmark disappeared before delete")?;
                Ok(DeletedBookmark {
                    url: b.url,
                    title: b.title,
                    description: b.description,
                    tags: b.tags,
                    folder_path: self.db.folder_path_for_bookmark(*id)?,
                })
            })
            .collect()
    }

    fn begin_input(&mut self, kind: InputKind, initial: &str) {
        self.input = Input::new(initial.to_string());
        self.mode = Mode::Input(kind);
    }

    fn submit_input(&mut self) {
        let value = self.input.value().trim().to_string();
        let kind = match &self.mode {
            Mode::Input(k) => k.clone(),
            _ => return,
        };
        self.mode = Mode::Normal;
        self.input.reset();

        match kind {
            InputKind::AddUrl => self.action_add_url(&value),
            InputKind::NewFolder => self.action_new_folder(&value),
            InputKind::RenameFolder(id) => {
                if !value.is_empty() {
                    match self.db.rename_folder(id, &value) {
                        Ok(()) => {
                            self.reload_sidebar();
                            self.reload_bookmarks_preserve();
                            self.status = format!("folder renamed to `{value}`");
                        }
                        // e.g. a sibling folder already has that name
                        Err(e) => self.status = format!("rename failed: {e:#}"),
                    }
                }
            }
            InputKind::EditTags(id) => {
                let tags: Vec<String> = value
                    .split_whitespace()
                    .map(normalize_tag)
                    .filter(|t| !t.is_empty())
                    .collect();
                match self.db.set_tags(id, &tags) {
                    Ok(()) => {
                        self.reload_sidebar();
                        self.reload_bookmarks_preserve();
                        self.status = "tags updated".into();
                    }
                    Err(e) => self.status = format!("tag update failed: {e:#}"),
                }
            }
            InputKind::MoveBookmarks(ids) => {
                // An empty path moves to Unfiled; otherwise the "a/b/c" path is
                // resolved (folders created as needed).
                let segments: Vec<String> = value
                    .split('/')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                let folder = if segments.is_empty() {
                    Ok(None)
                } else {
                    self.db.folder_for_path(&segments)
                };
                match folder {
                    Ok(fid) => {
                        let mut n = 0;
                        let mut failed = 0;
                        for id in &ids {
                            if self.db.set_folder(*id, fid).is_ok() {
                                n += 1;
                            } else {
                                failed += 1;
                            }
                        }
                        self.marked.clear();
                        self.reload_sidebar();
                        self.reload_bookmarks_preserve();
                        let dest = if segments.is_empty() {
                            "Unfiled".to_string()
                        } else {
                            segments.join("/")
                        };
                        self.status = format!("moved {n} to {dest}; {failed} failed");
                    }
                    Err(e) => self.status = format!("move failed: {e}"),
                }
            }
            InputKind::AddTagsMany(ids) => {
                let tags: Vec<String> = value
                    .split_whitespace()
                    .map(normalize_tag)
                    .filter(|t| !t.is_empty())
                    .collect();
                if tags.is_empty() {
                    self.status = "no tags given".into();
                } else {
                    let mut n = 0;
                    let mut failed = 0;
                    for id in &ids {
                        if self.db.add_tags(*id, &tags).is_ok() {
                            n += 1;
                        } else {
                            failed += 1;
                        }
                    }
                    self.marked.clear();
                    self.reload_sidebar();
                    self.reload_bookmarks_preserve();
                    self.status = format!("tagged {n}; {failed} failed");
                }
            }
            InputKind::RenameTag(old) => {
                if value.is_empty() {
                    self.status = "rename cancelled".into();
                } else {
                    match self.db.rename_tag(&old, &value) {
                        Ok(()) => {
                            self.reload_sidebar();
                            self.reload_bookmarks();
                            self.status = format!("tag `{old}` → `{value}`");
                        }
                        Err(e) => self.status = format!("rename failed: {e:#}"),
                    }
                }
            }
            InputKind::Search => {
                if value.is_empty() {
                    self.reload_bookmarks();
                } else {
                    self.run_search(&value);
                }
            }
            InputKind::SettingsUrl => {
                if value.is_empty() {
                    self.status = "settings cancelled".into();
                } else {
                    // Second step: collect the token (blank so it is not shown).
                    self.begin_input(InputKind::SettingsToken(value), "");
                }
            }
            InputKind::SettingsToken(url) => {
                if value.is_empty() {
                    self.status = "settings cancelled (no token)".into();
                } else {
                    self.apply_linkding_settings(url, value);
                }
            }
        }
    }

    /// Persist linkding settings and switch the live backend to them.
    fn apply_linkding_settings(&mut self, url: String, token: String) {
        let settings = crate::config::Settings {
            backend: Some("linkding".into()),
            linkding_url: Some(url.clone()),
            linkding_token: Some(token.clone()),
        };
        if let Err(e) = crate::config::save_settings(&settings) {
            self.status = format!("could not save settings: {e:#}");
            return;
        }
        match crate::linkding::LinkdingStore::new(&url, &token) {
            Ok(store) => {
                self.generation = self.generation.wrapping_add(1);
                self.db = Box::new(store);
                self.preview_requested.clear();
                self.status = "linkding configured".into();
                // reload_* will overwrite status with a backend error if the
                // server is unreachable or the token is wrong.
                self.reload_sidebar();
                self.reload_bookmarks();
            }
            Err(e) => self.status = format!("invalid linkding settings: {e:#}"),
        }
    }

    fn action_add_url(&mut self, raw: &str) {
        match sanitize::sanitize(raw) {
            Ok(url) => {
                let folder = self.selected_folder_id();
                match self.db.upsert_bookmark(folder, &url, "", "") {
                    Ok((id, _)) => {
                        self.reload_bookmarks();
                        // select the new bookmark and scrape it
                        if let Some(pos) = self.bookmarks.iter().position(|b| b.id == id) {
                            self.list_state.select(Some(pos));
                        }
                        self.status = "added · scraping…".into();
                        self.spawn_scrape(id, url);
                    }
                    Err(e) => self.status = format!("add failed: {e}"),
                }
            }
            Err(e) => self.status = format!("rejected: {e}"),
        }
    }

    fn action_new_folder(&mut self, name: &str) {
        if name.is_empty() {
            return;
        }
        // Nest under the selected folder if one is selected.
        let parent = self.selected_folder_id();
        match self.db.create_folder(parent, name) {
            Ok(_) => {
                self.reload_sidebar();
                self.status = format!("folder \"{name}\" created");
            }
            Err(e) => self.status = format!("folder failed: {e}"),
        }
    }

    // ---- rendering -----------------------------------------------------

    fn draw(&mut self, f: &mut Frame) {
        let root = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(3), Constraint::Length(1)])
            .split(f.area());

        let show_preview = root[0].width >= 90;
        let cols = if show_preview {
            Layout::default()
                .direction(Direction::Horizontal)
                .constraints([
                    Constraint::Length(26),
                    Constraint::Min(24),
                    Constraint::Length(38),
                ])
                .split(root[0])
        } else {
            Layout::default()
                .direction(Direction::Horizontal)
                .constraints([Constraint::Length(26), Constraint::Min(24)])
                .split(root[0])
        };

        self.draw_sidebar(f, cols[0]);
        self.draw_list(f, cols[1]);
        if show_preview {
            self.draw_detail(f, cols[2]);
        }
        self.draw_status(f, root[1]);

        if let Mode::Help = self.mode {
            draw_help(f);
        }
    }

    fn draw_sidebar(&mut self, f: &mut Frame, area: Rect) {
        let items: Vec<ListItem> = self
            .sidebar
            .iter()
            .map(|s| ListItem::new(sidebar_label(s)))
            .collect();
        let focused = self.focus == Focus::Sidebar;
        let list = List::new(items)
            .block(pane_block("Folders / Tags", focused))
            .highlight_style(highlight(focused))
            .highlight_symbol("");
        f.render_stateful_widget(list, area, &mut self.sidebar_state);
    }

    fn draw_list(&mut self, f: &mut Frame, area: Rect) {
        let items: Vec<ListItem> = self
            .bookmarks
            .iter()
            .map(|b| {
                let mark = if self.marked.contains(&b.id) {
                    "✓ "
                } else {
                    ""
                };
                let mut lines = vec![Line::from(Span::styled(
                    format!(
                        "{mark}{}",
                        trunc(
                            b.label(),
                            area.width.saturating_sub(3 + mark.len() as u16) as usize
                        )
                    ),
                    Style::default().add_modifier(Modifier::BOLD),
                ))];
                let mut meta = trunc(&host_of(&b.url), 40);
                if !b.tags.is_empty() {
                    meta.push_str("  #");
                    meta.push_str(&b.tags.join(" #"));
                }
                lines.push(Line::from(Span::styled(
                    trunc(&meta, area.width.saturating_sub(3) as usize),
                    Style::default().fg(Color::DarkGray),
                )));
                ListItem::new(lines)
            })
            .collect();

        let focused = self.focus == Focus::List;
        let title = format!("Bookmarks ({})", self.bookmarks.len());
        let list = List::new(items)
            .block(pane_block(&title, focused))
            .highlight_style(highlight(focused))
            .highlight_symbol("▌ ");
        f.render_stateful_widget(list, area, &mut self.list_state);
    }

    fn draw_detail(&mut self, f: &mut Frame, area: Rect) {
        let block = pane_block("Preview", false);
        let inner = block.inner(area);
        f.render_widget(block, area);

        let Some(bm) = self.selected_bookmark().cloned() else {
            return;
        };

        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Percentage(55), Constraint::Percentage(45)])
            .split(inner);

        // image (or placeholder)
        if let Some((_, proto)) = self.preview.as_mut() {
            let widget = StatefulImage::default().resize(Resize::Fit(None));
            f.render_stateful_widget(widget, rows[0], proto);
        } else {
            let placeholder = Paragraph::new("no preview image\n(press r to scrape)")
                .alignment(Alignment::Center)
                .style(Style::default().fg(Color::DarkGray));
            f.render_widget(placeholder, rows[0]);
        }

        // text details
        let mut text = Text::default();
        text.push_line(Line::from(Span::styled(
            bm.title.clone(),
            Style::default().add_modifier(Modifier::BOLD),
        )));
        text.push_line(Line::from(Span::styled(
            bm.url.clone(),
            Style::default().fg(Color::Cyan),
        )));
        if !bm.tags.is_empty() {
            text.push_line(Line::from(Span::styled(
                format!("#{}", bm.tags.join(" #")),
                Style::default().fg(Color::Green),
            )));
        }
        if !bm.description.is_empty() {
            text.push_line(Line::from(""));
            text.push_line(Line::from(bm.description.clone()));
        }
        let para = Paragraph::new(text).wrap(Wrap { trim: true });
        f.render_widget(para, rows[1]);
    }

    fn draw_status(&mut self, f: &mut Frame, area: Rect) {
        match &self.mode {
            Mode::Input(kind) => {
                let prompt = match kind {
                    InputKind::AddUrl => "add url> ",
                    InputKind::NewFolder => "new folder> ",
                    InputKind::RenameFolder(_) => "rename> ",
                    InputKind::EditTags(_) => "tags (space-sep)> ",
                    InputKind::MoveBookmarks(_) => "move to folder (a/b, empty=unfiled)> ",
                    InputKind::AddTagsMany(_) => "add tags to selection (space-sep)> ",
                    InputKind::RenameTag(_) => "rename tag (merges if it exists)> ",
                    InputKind::Search => "search> ",
                    InputKind::SettingsUrl => "linkding URL (empty=cancel)> ",
                    InputKind::SettingsToken(_) => "linkding API token> ",
                };
                let text = format!("{prompt}{}", self.input.value());
                f.render_widget(
                    Paragraph::new(text).style(Style::default().fg(Color::Yellow)),
                    area,
                );
                // place cursor
                let x = area.x + (prompt.chars().count() + self.input.visual_cursor()) as u16;
                f.set_cursor_position((x.min(area.x + area.width - 1), area.y));
            }
            _ => {
                let mut status = self.status.clone();
                if self.pending_jobs > 0 {
                    status = format!("⟳ scraping ({}) · {status}", self.pending_jobs);
                }
                f.render_widget(
                    Paragraph::new(status).style(Style::default().fg(Color::DarkGray)),
                    area,
                );
            }
        }
    }
}

// ---- free helpers -------------------------------------------------------

fn step(state: &mut ListState, len: usize, delta: isize) {
    if len == 0 {
        state.select(None);
        return;
    }
    let cur = state.selected().unwrap_or(0) as isize;
    let next = (cur + delta).clamp(0, len as isize - 1);
    state.select(Some(next as usize));
}

fn pane_block(title: &str, focused: bool) -> Block<'static> {
    let color = if focused {
        Color::Yellow
    } else {
        Color::DarkGray
    };
    Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(color))
        .title(Span::styled(
            format!(" {title} "),
            Style::default().fg(if focused { Color::Yellow } else { Color::Gray }),
        ))
}

fn highlight(focused: bool) -> Style {
    if focused {
        Style::default()
            .bg(Color::Yellow)
            .fg(Color::Black)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().add_modifier(Modifier::REVERSED)
    }
}

fn sidebar_label(s: &Sidebar) -> Line<'static> {
    match s {
        Sidebar::All => Line::from("★ All"),
        Sidebar::Unfiled => Line::from("◌ Unfiled"),
        Sidebar::Folder(node) => {
            let indent = "  ".repeat(node.depth);
            Line::from(format!(
                "{indent}▸ {} ({})",
                node.folder.name, node.direct_count
            ))
        }
        Sidebar::Tag(name, count) => Line::from(Span::styled(
            format!("#{name} ({count})"),
            Style::default().fg(Color::Green),
        )),
    }
}

fn draw_help(f: &mut Frame) {
    let area = centered(62, 80, f.area());
    f.render_widget(Clear, area);
    let help = "\
 Movement               Bookmarks
  j / k   up / down       Enter  open / focus list
  g / G   top / bottom    o      open in browser
  Tab     switch pane     a      add url (+ scrape)
  h / l   switch pane     e      edit tags  (bulk: add tags)
                          m      move to folder
 Sidebar                  r      re-scrape selected
  n   new folder          d      delete       u  undo delete
  R   rename folder/tag
  d   delete folder     Bulk selection
      (bookmarks kept)    Space  mark / unmark row
                          Esc    clear selection
 Other                    (d / m / e act on all marked)
  /    search
  S    settings (linkding API key)
  F5   refresh from backend
  ?    toggle this help    q  quit    Ctrl-C  quit
";
    let block = Block::default()
        .borders(Borders::ALL)
        .title(" Help — keybindings ")
        .border_style(Style::default().fg(Color::Yellow));
    f.render_widget(Paragraph::new(help).block(block), area);
}

fn centered(pct_x: u16, pct_y: u16, area: Rect) -> Rect {
    let v = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - pct_y) / 2),
            Constraint::Percentage(pct_y),
            Constraint::Percentage((100 - pct_y) / 2),
        ])
        .split(area);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - pct_x) / 2),
            Constraint::Percentage(pct_x),
            Constraint::Percentage((100 - pct_x) / 2),
        ])
        .split(v[1])[1]
}

fn trunc(s: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn host_of(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_string()))
        .unwrap_or_else(|| url.to_string())
}
