//! Domain types shared between storage, import, scraping and the TUI.

use serde::Serialize;

/// A folder in the bookmark tree. `parent_id == None` means a top-level folder.
#[derive(Debug, Clone)]
pub struct Folder {
    pub id: i64,
    pub parent_id: Option<i64>,
    pub name: String,
}

/// A single bookmark.
#[derive(Debug, Clone, Serialize)]
pub struct Bookmark {
    pub id: i64,
    pub url: String,
    pub title: String,
    pub description: String,
    /// Filename (relative to the image cache dir) of a cached preview image.
    pub image_path: Option<String>,
    pub tags: Vec<String>,
}

impl Bookmark {
    /// Human-friendly display label: the title if present, else the URL.
    pub fn label(&self) -> &str {
        if self.title.trim().is_empty() {
            &self.url
        } else {
            &self.title
        }
    }
}

/// A node used when rendering the folder tree: a folder plus its depth and the
/// number of bookmarks directly inside it.
#[derive(Debug, Clone)]
pub struct FolderNode {
    pub folder: Folder,
    pub depth: usize,
    pub direct_count: i64,
}
