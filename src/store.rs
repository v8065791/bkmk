//! Backend-agnostic storage interface.
//!
//! The TUI and CLI talk to a `Store`, not to a concrete database. Two backends
//! implement it:
//!
//! - [`crate::db::Db`] — the default, an embedded single-file sqlite database.
//!   Fully local, folders are first-class, no server required.
//! - [`crate::linkding::LinkdingStore`] — a REST client for a self-hosted
//!   linkding server, so the terminal, the browser extension and the phone all
//!   share one store. Folders are encoded as reserved tags (see `linkding`).
//!
//! Folders are addressed by an `i64` id in this interface. sqlite uses real row
//! ids; the linkding backend synthesises stable ids for the folder paths it
//! derives from tags.

use anyhow::Result;

use crate::config;
use crate::db::Db;
use crate::linkding::LinkdingStore;
use crate::model::{Bookmark, FolderNode};

/// Open the configured storage backend. Defaults to the embedded sqlite
/// database; set `BKMK_BACKEND=linkding` (+ URL/token) to use a linkding server.
pub fn open() -> Result<Box<dyn Store>> {
    match config::backend()? {
        config::Backend::Sqlite => Ok(Box::new(Db::open(&config::db_path()?)?)),
        config::Backend::Linkding { url, token } => Ok(Box::new(LinkdingStore::new(&url, &token)?)),
    }
}

pub trait Store {
    // ---- folders ----
    fn folder_tree(&self) -> Result<Vec<FolderNode>>;
    fn folder_for_path(&self, path: &[String]) -> Result<Option<i64>>;
    /// Stable folder path for a bookmark, suitable for snapshots across
    /// backend cache rebuilds where synthetic ids may change.
    fn folder_path_for_bookmark(&self, id: i64) -> Result<Option<Vec<String>>>;
    fn create_folder(&self, parent_id: Option<i64>, name: &str) -> Result<i64>;
    fn rename_folder(&self, id: i64, name: &str) -> Result<()>;
    fn delete_folder(&self, id: i64) -> Result<()>;

    // ---- bookmarks ----
    fn all_bookmarks(&self) -> Result<Vec<Bookmark>>;
    fn bookmarks_in_folder(&self, folder_id: Option<i64>) -> Result<Vec<Bookmark>>;
    fn bookmarks_with_tag(&self, tag: &str) -> Result<Vec<Bookmark>>;
    fn get_bookmark(&self, id: i64) -> Result<Option<Bookmark>>;
    fn search(&self, query: &str) -> Result<Vec<Bookmark>>;
    fn upsert_bookmark(
        &self,
        folder_id: Option<i64>,
        url: &str,
        title: &str,
        description: &str,
    ) -> Result<(i64, bool)>;
    fn update_meta(&self, id: i64, title: &str, description: &str) -> Result<()>;
    fn set_image(&self, id: i64, image_path: Option<&str>) -> Result<()>;
    fn set_folder(&self, id: i64, folder_id: Option<i64>) -> Result<()>;
    fn delete_bookmark(&self, id: i64) -> Result<()>;

    /// A remote preview-image URL the backend already knows about (e.g. one
    /// linkding scraped), for automatic thumbnails without re-scraping the page.
    /// The default is `None` — the sqlite backend caches images locally instead.
    fn preview_url(&self, _id: i64) -> Result<Option<String>> {
        Ok(None)
    }

    // ---- tags ----
    fn set_tags(&self, id: i64, tags: &[String]) -> Result<()>;
    fn add_tags(&self, id: i64, tags: &[String]) -> Result<()>;
    fn all_tags(&self) -> Result<Vec<(String, i64)>>;
    /// Rename a tag everywhere it appears, merging into `new` if it already
    /// exists.
    fn rename_tag(&self, old: &str, new: &str) -> Result<()>;
    /// Remove a tag from every bookmark that currently has it. A default
    /// method: it needs no backend-specific SQL/API call, only
    /// `bookmarks_with_tag` + `set_tags`, which every backend already
    /// implements.
    fn delete_tag(&self, name: &str) -> Result<()> {
        let target = name.trim().to_lowercase();
        for b in self.bookmarks_with_tag(name)? {
            let remaining: Vec<String> = b
                .tags
                .into_iter()
                .filter(|t| t.trim().to_lowercase() != target)
                .collect();
            self.set_tags(b.id, &remaining)?;
        }
        Ok(())
    }

    /// Re-read from the underlying source, discarding cached state. No-op for
    /// backends that don't cache (sqlite); linkding re-fetches from the server
    /// so changes made in the browser / on mobile become visible.
    fn refresh(&self) -> Result<()> {
        Ok(())
    }

    /// Host that preview images may be fetched from with the internal-host
    /// guard relaxed (the trusted, user-configured server). `None` = no
    /// exception, so the normal SSRF guard always applies.
    fn trusted_image_host(&self) -> Option<String> {
        None
    }

    // ---- optional bulk hooks (used by import) ----
    /// Begin a bulk operation. Backends that support transactions batch here;
    /// the default is a no-op.
    fn begin_bulk(&self) -> Result<()> {
        Ok(())
    }
    /// Commit a bulk operation opened with [`Store::begin_bulk`].
    fn commit_bulk(&self) -> Result<()> {
        Ok(())
    }
}

impl Store for Db {
    fn folder_tree(&self) -> Result<Vec<FolderNode>> {
        Db::folder_tree(self)
    }
    fn folder_for_path(&self, path: &[String]) -> Result<Option<i64>> {
        Db::folder_for_path(self, path)
    }
    fn folder_path_for_bookmark(&self, id: i64) -> Result<Option<Vec<String>>> {
        Db::folder_path_for_bookmark(self, id)
    }
    fn create_folder(&self, parent_id: Option<i64>, name: &str) -> Result<i64> {
        Db::create_folder(self, parent_id, name)
    }
    fn rename_folder(&self, id: i64, name: &str) -> Result<()> {
        Db::rename_folder(self, id, name)
    }
    fn delete_folder(&self, id: i64) -> Result<()> {
        Db::delete_folder(self, id)
    }

    fn all_bookmarks(&self) -> Result<Vec<Bookmark>> {
        Db::all_bookmarks(self)
    }
    fn bookmarks_in_folder(&self, folder_id: Option<i64>) -> Result<Vec<Bookmark>> {
        Db::bookmarks_in_folder(self, folder_id)
    }
    fn bookmarks_with_tag(&self, tag: &str) -> Result<Vec<Bookmark>> {
        Db::bookmarks_with_tag(self, tag)
    }
    fn get_bookmark(&self, id: i64) -> Result<Option<Bookmark>> {
        Db::get_bookmark(self, id)
    }
    fn search(&self, query: &str) -> Result<Vec<Bookmark>> {
        Db::search(self, query)
    }
    fn upsert_bookmark(
        &self,
        folder_id: Option<i64>,
        url: &str,
        title: &str,
        description: &str,
    ) -> Result<(i64, bool)> {
        Db::upsert_bookmark(self, folder_id, url, title, description)
    }
    fn update_meta(&self, id: i64, title: &str, description: &str) -> Result<()> {
        Db::update_meta(self, id, title, description)
    }
    fn set_image(&self, id: i64, image_path: Option<&str>) -> Result<()> {
        Db::set_image(self, id, image_path)
    }
    fn set_folder(&self, id: i64, folder_id: Option<i64>) -> Result<()> {
        Db::set_folder(self, id, folder_id)
    }
    fn delete_bookmark(&self, id: i64) -> Result<()> {
        Db::delete_bookmark(self, id)
    }

    fn set_tags(&self, id: i64, tags: &[String]) -> Result<()> {
        Db::set_tags(self, id, tags)
    }
    fn add_tags(&self, id: i64, tags: &[String]) -> Result<()> {
        Db::add_tags(self, id, tags)
    }
    fn all_tags(&self) -> Result<Vec<(String, i64)>> {
        Db::all_tags(self)
    }
    fn rename_tag(&self, old: &str, new: &str) -> Result<()> {
        Db::rename_tag(self, old, new)
    }

    fn begin_bulk(&self) -> Result<()> {
        self.conn.execute_batch("BEGIN")?;
        Ok(())
    }
    fn commit_bulk(&self) -> Result<()> {
        self.conn.execute_batch("COMMIT")?;
        Ok(())
    }
}
