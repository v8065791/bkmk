//! Storage layer: a single bundled-sqlite database.
//!
//! Schema:
//! - `folders`        self-referencing tree (parent_id -> folders.id)
//! - `bookmarks`      one row per link, optionally in a folder
//! - `tags` + `bookmark_tags`   many-to-many tags
//! - `bookmarks_fts`  FTS5 index over title/description/url kept in sync by
//!   triggers, used for fast search.

use std::time::Duration;

use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension, Row};

use crate::model::{Bookmark, Folder, FolderNode};

/// Upper bounds on stored text. A bookmark export (or a hostile page's
/// `og:` metadata) can contain pathologically long titles/descriptions/tags;
/// clamping keeps the database small and the TUI's rendering predictable.
const MAX_TITLE: usize = 500;
const MAX_DESC: usize = 2000;
const MAX_TAG: usize = 64;

/// Trim, drop control characters, and clamp to at most `max` characters
/// (char-safe, never splitting a UTF-8 code point).
fn clamp_text(s: &str, max: usize) -> String {
    s.trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(max)
        .collect()
}

const SCHEMA: &str = r#"
PRAGMA foreign_keys = ON;

CREATE TABLE IF NOT EXISTS folders (
    id         INTEGER PRIMARY KEY,
    parent_id  INTEGER REFERENCES folders(id) ON DELETE CASCADE,
    name       TEXT NOT NULL,
    created_at INTEGER NOT NULL DEFAULT (strftime('%s','now')),
    UNIQUE(parent_id, name)
);

CREATE TABLE IF NOT EXISTS bookmarks (
    id          INTEGER PRIMARY KEY,
    folder_id   INTEGER REFERENCES folders(id) ON DELETE SET NULL,
    url         TEXT NOT NULL UNIQUE,
    title       TEXT NOT NULL DEFAULT '',
    description TEXT NOT NULL DEFAULT '',
    image_path  TEXT,
    created_at  INTEGER NOT NULL DEFAULT (strftime('%s','now')),
    updated_at  INTEGER NOT NULL DEFAULT (strftime('%s','now'))
);
CREATE INDEX IF NOT EXISTS idx_bookmarks_folder ON bookmarks(folder_id);

CREATE TABLE IF NOT EXISTS tags (
    id   INTEGER PRIMARY KEY,
    name TEXT NOT NULL UNIQUE
);

CREATE TABLE IF NOT EXISTS bookmark_tags (
    bookmark_id INTEGER NOT NULL REFERENCES bookmarks(id) ON DELETE CASCADE,
    tag_id      INTEGER NOT NULL REFERENCES tags(id) ON DELETE CASCADE,
    PRIMARY KEY (bookmark_id, tag_id)
);
CREATE INDEX IF NOT EXISTS idx_bt_tag ON bookmark_tags(tag_id);

CREATE VIRTUAL TABLE IF NOT EXISTS bookmarks_fts USING fts5(
    title, description, url,
    content='bookmarks', content_rowid='id',
    tokenize='unicode61'
);

CREATE TRIGGER IF NOT EXISTS bookmarks_ai AFTER INSERT ON bookmarks BEGIN
    INSERT INTO bookmarks_fts(rowid, title, description, url)
    VALUES (new.id, new.title, new.description, new.url);
END;
CREATE TRIGGER IF NOT EXISTS bookmarks_ad AFTER DELETE ON bookmarks BEGIN
    INSERT INTO bookmarks_fts(bookmarks_fts, rowid, title, description, url)
    VALUES ('delete', old.id, old.title, old.description, old.url);
END;
CREATE TRIGGER IF NOT EXISTS bookmarks_au AFTER UPDATE ON bookmarks BEGIN
    INSERT INTO bookmarks_fts(bookmarks_fts, rowid, title, description, url)
    VALUES ('delete', old.id, old.title, old.description, old.url);
    INSERT INTO bookmarks_fts(rowid, title, description, url)
    VALUES (new.id, new.title, new.description, new.url);
END;
"#;

pub struct Db {
    pub conn: Connection,
}

impl Db {
    /// Open (creating if needed) the database at `path` and apply the schema.
    pub fn open(path: &std::path::Path) -> Result<Self> {
        let conn = Connection::open(path)
            .with_context(|| format!("opening database at {}", path.display()))?;
        conn.busy_timeout(Duration::from_secs(5))
            .context("setting sqlite busy timeout")?;
        // `journal_mode=WAL` returns a row, so it must go through execute_batch
        // rather than pragma_update.
        conn.execute_batch("PRAGMA journal_mode=WAL;")
            .context("enabling WAL")?;
        conn.execute_batch(SCHEMA).context("applying schema")?;
        Ok(Self { conn })
    }

    /// In-memory database, used by tests.
    #[cfg(test)]
    pub fn open_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.execute_batch(SCHEMA)?;
        Ok(Self { conn })
    }

    // ---- folders -------------------------------------------------------

    /// Create a folder, or return the id of the existing one with that name
    /// under the same parent.
    pub fn create_folder(&self, parent_id: Option<i64>, name: &str) -> Result<i64> {
        let name = name.trim();
        if let Some(id) = self.find_folder(parent_id, name)? {
            return Ok(id);
        }
        self.conn.execute(
            "INSERT INTO folders(parent_id, name) VALUES (?1, ?2)",
            params![parent_id, name],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    fn find_folder(&self, parent_id: Option<i64>, name: &str) -> Result<Option<i64>> {
        let id = self
            .conn
            .query_row(
                "SELECT id FROM folders WHERE name = ?1 AND parent_id IS ?2",
                params![name, parent_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(id)
    }

    /// Resolve a `/`-style path like `["Bookmarks Bar", "Rust"]`, creating any
    /// missing folders. Used by importers to mirror browser folder structure.
    pub fn folder_for_path(&self, path: &[String]) -> Result<Option<i64>> {
        let mut parent: Option<i64> = None;
        for segment in path {
            let seg = segment.trim();
            if seg.is_empty() {
                continue;
            }
            parent = Some(self.create_folder(parent, seg)?);
        }
        Ok(parent)
    }

    pub fn folder_path_for_bookmark(&self, bookmark_id: i64) -> Result<Option<Vec<String>>> {
        let mut current: Option<i64> = self
            .conn
            .query_row(
                "SELECT folder_id FROM bookmarks WHERE id = ?1",
                params![bookmark_id],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        let mut path = Vec::new();
        while let Some(id) = current {
            let (name, parent) = self.conn.query_row(
                "SELECT name, parent_id FROM folders WHERE id = ?1",
                params![id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<i64>>(1)?)),
            )?;
            path.push(name);
            current = parent;
        }
        path.reverse();
        Ok((!path.is_empty()).then_some(path))
    }

    pub fn rename_folder(&self, id: i64, name: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE folders SET name = ?2 WHERE id = ?1",
            params![id, name.trim()],
        )?;
        Ok(())
    }

    /// Delete a folder. Child folders cascade; bookmarks inside become unfiled.
    pub fn delete_folder(&self, id: i64) -> Result<()> {
        self.conn
            .execute("DELETE FROM folders WHERE id = ?1", params![id])?;
        Ok(())
    }

    /// Return the whole folder tree as a depth-first ordered list, each entry
    /// carrying its depth and direct bookmark count.
    pub fn folder_tree(&self) -> Result<Vec<FolderNode>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, parent_id, name FROM folders ORDER BY name COLLATE NOCASE")?;
        let folders: Vec<Folder> = stmt
            .query_map([], |r| {
                Ok(Folder {
                    id: r.get(0)?,
                    parent_id: r.get(1)?,
                    name: r.get(2)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;

        let mut out = Vec::new();
        self.push_children(None, 0, &folders, &mut out)?;
        Ok(out)
    }

    fn push_children(
        &self,
        parent: Option<i64>,
        depth: usize,
        all: &[Folder],
        out: &mut Vec<FolderNode>,
    ) -> Result<()> {
        for f in all.iter().filter(|f| f.parent_id == parent) {
            let direct_count: i64 = self.conn.query_row(
                "SELECT COUNT(*) FROM bookmarks WHERE folder_id = ?1",
                params![f.id],
                |r| r.get(0),
            )?;
            out.push(FolderNode {
                folder: f.clone(),
                depth,
                direct_count,
            });
            self.push_children(Some(f.id), depth + 1, all, out)?;
        }
        Ok(())
    }

    // ---- bookmarks -----------------------------------------------------

    /// Insert or update a bookmark keyed by URL. Returns its id and whether it
    /// was newly created.
    pub fn upsert_bookmark(
        &self,
        folder_id: Option<i64>,
        url: &str,
        title: &str,
        description: &str,
    ) -> Result<(i64, bool)> {
        // Sanitize at the storage boundary: reject dangerous schemes and strip
        // tracking params, so nothing unsafe is ever persisted regardless of
        // caller. Idempotent for already-clean URLs.
        let url = crate::sanitize::sanitize(url).map_err(|e| anyhow::anyhow!("unsafe url: {e}"))?;
        let title = clamp_text(title, MAX_TITLE);
        let description = clamp_text(description, MAX_DESC);
        let existing: Option<i64> = self
            .conn
            .query_row(
                "SELECT id FROM bookmarks WHERE url = ?1",
                params![url],
                |r| r.get(0),
            )
            .optional()?;

        if let Some(id) = existing {
            // Only fill in metadata that is currently empty; never clobber a
            // good title/description with a blank one from a bare re-add.
            self.conn.execute(
                "UPDATE bookmarks SET
                    folder_id = COALESCE(?2, folder_id),
                    title = CASE WHEN ?3 <> '' THEN ?3 ELSE title END,
                    description = CASE WHEN ?4 <> '' THEN ?4 ELSE description END,
                    updated_at = strftime('%s','now')
                 WHERE id = ?1",
                params![id, folder_id, title, description],
            )?;
            Ok((id, false))
        } else {
            self.conn.execute(
                "INSERT INTO bookmarks(folder_id, url, title, description)
                 VALUES (?1, ?2, ?3, ?4)",
                params![folder_id, url, title, description],
            )?;
            Ok((self.conn.last_insert_rowid(), true))
        }
    }

    pub fn update_meta(&self, id: i64, title: &str, description: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE bookmarks SET title = ?2, description = ?3, updated_at = strftime('%s','now') WHERE id = ?1",
            params![id, clamp_text(title, MAX_TITLE), clamp_text(description, MAX_DESC)],
        )?;
        Ok(())
    }

    /// Move a bookmark into a folder (`None` = unfiled / top level).
    pub fn set_folder(&self, id: i64, folder_id: Option<i64>) -> Result<()> {
        self.conn.execute(
            "UPDATE bookmarks SET folder_id = ?2, updated_at = strftime('%s','now') WHERE id = ?1",
            params![id, folder_id],
        )?;
        Ok(())
    }

    pub fn set_image(&self, id: i64, image_path: Option<&str>) -> Result<()> {
        self.conn.execute(
            "UPDATE bookmarks SET image_path = ?2 WHERE id = ?1",
            params![id, image_path],
        )?;
        Ok(())
    }

    pub fn delete_bookmark(&self, id: i64) -> Result<()> {
        self.conn
            .execute("DELETE FROM bookmarks WHERE id = ?1", params![id])?;
        Ok(())
    }

    /// Bookmarks directly inside a folder. `folder_id == None` selects unfiled
    /// bookmarks.
    pub fn bookmarks_in_folder(&self, folder_id: Option<i64>) -> Result<Vec<Bookmark>> {
        let sql = format!("{BASE} WHERE b.folder_id IS ?1 ORDER BY b.title COLLATE NOCASE, b.url",);
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params![folder_id], map_bookmark)?;
        collect(rows)
    }

    pub fn all_bookmarks(&self) -> Result<Vec<Bookmark>> {
        let sql = format!("{BASE} ORDER BY b.title COLLATE NOCASE, b.url");
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map([], map_bookmark)?;
        collect(rows)
    }

    pub fn get_bookmark(&self, id: i64) -> Result<Option<Bookmark>> {
        let sql = format!("{BASE} WHERE b.id = ?1");
        let mut stmt = self.conn.prepare(&sql)?;
        let bm = stmt.query_row(params![id], map_bookmark).optional()?;
        Ok(bm)
    }

    /// Full-text search over title/description/url. User input is tokenized and
    /// each token becomes a prefix match, so partial words work and FTS syntax
    /// in the raw input can never cause an error.
    pub fn search(&self, query: &str) -> Result<Vec<Bookmark>> {
        let match_expr = build_fts_query(query);
        if match_expr.is_empty() {
            return self.all_bookmarks();
        }
        let sql = format!(
            "{BASE} JOIN bookmarks_fts ON bookmarks_fts.rowid = b.id \
             WHERE bookmarks_fts MATCH ?1 ORDER BY rank"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params![match_expr], map_bookmark)?;
        collect(rows)
    }

    // ---- tags ----------------------------------------------------------

    /// Replace the full tag set of a bookmark. Tag names are normalized
    /// (trimmed, lowercased, commas stripped) and de-duplicated.
    pub fn set_tags(&self, bookmark_id: i64, tags: &[String]) -> Result<()> {
        // SAVEPOINT composes with the importer's outer bulk transaction.
        self.conn.execute_batch("SAVEPOINT bkmk_set_tags")?;
        let result = (|| -> Result<()> {
            self.conn.execute(
                "DELETE FROM bookmark_tags WHERE bookmark_id = ?1",
                params![bookmark_id],
            )?;
            let mut seen = std::collections::BTreeSet::new();
            for raw in tags {
                let name = normalize_tag(raw);
                if name.is_empty() || !seen.insert(name.clone()) {
                    continue;
                }
                self.conn.execute(
                    "INSERT OR IGNORE INTO tags(name) VALUES (?1)",
                    params![name],
                )?;
                let tid = self.conn.query_row(
                    "SELECT id FROM tags WHERE name = ?1",
                    params![name],
                    |r| r.get::<_, i64>(0),
                )?;
                self.conn.execute(
                    "INSERT OR IGNORE INTO bookmark_tags(bookmark_id, tag_id) VALUES (?1, ?2)",
                    params![bookmark_id, tid],
                )?;
            }
            self.conn.execute(
                "DELETE FROM tags WHERE id NOT IN (SELECT tag_id FROM bookmark_tags)",
                [],
            )?;
            Ok(())
        })();
        match result {
            Ok(()) => self.conn.execute_batch("RELEASE bkmk_set_tags")?,
            Err(e) => {
                let _ = self
                    .conn
                    .execute_batch("ROLLBACK TO bkmk_set_tags; RELEASE bkmk_set_tags");
                return Err(e);
            }
        }
        Ok(())
    }

    /// Add tags to a bookmark without removing existing ones (used by import).
    pub fn add_tags(&self, bookmark_id: i64, tags: &[String]) -> Result<()> {
        let mut current = self.tags_for(bookmark_id)?;
        current.extend(tags.iter().cloned());
        self.set_tags(bookmark_id, &current)
    }

    pub fn tags_for(&self, bookmark_id: i64) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT t.name FROM tags t JOIN bookmark_tags bt ON bt.tag_id = t.id \
             WHERE bt.bookmark_id = ?1 ORDER BY t.name",
        )?;
        let rows = stmt.query_map(params![bookmark_id], |r| r.get::<_, String>(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Rename `old` to `new` across all bookmarks. If `new` already exists the
    /// two tags are merged (bookmarks tagged with both keep a single copy).
    pub fn rename_tag(&self, old: &str, new: &str) -> Result<()> {
        let old = normalize_tag(old);
        let new = normalize_tag(new);
        if new.is_empty() {
            anyhow::bail!("empty tag name");
        }
        let tx = self.conn.unchecked_transaction()?;
        let find = |name: &str| -> rusqlite::Result<Option<i64>> {
            tx.query_row("SELECT id FROM tags WHERE name = ?1", params![name], |r| {
                r.get(0)
            })
            .optional()
        };
        let Some(old_id) = find(&old)? else {
            return Ok(());
        };
        match find(&new)? {
            Some(new_id) if new_id != old_id => {
                // Merge: repoint links, skipping ones that would duplicate.
                tx.execute(
                    "UPDATE OR IGNORE bookmark_tags SET tag_id = ?2 WHERE tag_id = ?1",
                    params![old_id, new_id],
                )?;
                tx.execute(
                    "DELETE FROM bookmark_tags WHERE tag_id = ?1",
                    params![old_id],
                )?;
                tx.execute("DELETE FROM tags WHERE id = ?1", params![old_id])?;
            }
            _ => {
                tx.execute(
                    "UPDATE tags SET name = ?2 WHERE id = ?1",
                    params![old_id, new],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn all_tags(&self) -> Result<Vec<(String, i64)>> {
        let mut stmt = self.conn.prepare(
            "SELECT t.name, COUNT(bt.bookmark_id) FROM tags t \
             LEFT JOIN bookmark_tags bt ON bt.tag_id = t.id \
             GROUP BY t.id ORDER BY t.name COLLATE NOCASE",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn bookmarks_with_tag(&self, tag: &str) -> Result<Vec<Bookmark>> {
        let sql = format!(
            "{BASE} JOIN bookmark_tags bt ON bt.bookmark_id = b.id \
             JOIN tags t ON t.id = bt.tag_id \
             WHERE t.name = ?1 ORDER BY b.title COLLATE NOCASE, b.url"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params![normalize_tag(tag)], map_bookmark)?;
        collect(rows)
    }
}

/// Shared SELECT with a group-concatenated tag column (index 5).
const BASE: &str = "SELECT b.id, b.url, b.title, b.description, b.image_path, \
    (SELECT group_concat(t.name, ',') FROM bookmark_tags bt \
        JOIN tags t ON t.id = bt.tag_id WHERE bt.bookmark_id = b.id) AS tags \
    FROM bookmarks b";

fn map_bookmark(r: &Row) -> rusqlite::Result<Bookmark> {
    let tags_csv: Option<String> = r.get(5)?;
    // `group_concat` does not guarantee ordering, so sort for a stable display.
    let mut tags: Vec<String> = tags_csv
        .map(|s| s.split(',').map(|t| t.to_string()).collect())
        .unwrap_or_default();
    tags.sort();
    Ok(Bookmark {
        id: r.get(0)?,
        url: r.get(1)?,
        title: r.get(2)?,
        description: r.get(3)?,
        image_path: r.get(4)?,
        tags,
    })
}

fn collect<I>(rows: I) -> Result<Vec<Bookmark>>
where
    I: Iterator<Item = rusqlite::Result<Bookmark>>,
{
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Normalize a tag: trim, lowercase, drop commas (our CSV separator) and
/// control characters, then clamp to a sane length.
pub fn normalize_tag(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .to_lowercase()
        .chars()
        .filter(|c| *c != ',' && !c.is_control())
        .collect();
    clamp_text(&cleaned, MAX_TAG)
}

/// Turn free-text into a safe FTS5 MATCH expression: each whitespace token
/// becomes a quoted prefix term, combined with implicit AND.
fn build_fts_query(query: &str) -> String {
    query
        .split_whitespace()
        .map(|tok| {
            let escaped = tok.replace('"', "\"\"");
            format!("\"{escaped}\"*")
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_path_and_tree() {
        let db = Db::open_memory().unwrap();
        let id = db
            .folder_for_path(&["Bar".into(), "Rust".into()])
            .unwrap()
            .unwrap();
        // idempotent
        let id2 = db
            .folder_for_path(&["Bar".into(), "Rust".into()])
            .unwrap()
            .unwrap();
        assert_eq!(id, id2);
        let tree = db.folder_tree().unwrap();
        assert_eq!(tree.len(), 2);
        assert_eq!(tree[0].folder.name, "Bar");
        assert_eq!(tree[1].depth, 1);
    }

    #[test]
    fn upsert_and_search_and_tags() {
        let db = Db::open_memory().unwrap();
        let (id, created) = db
            .upsert_bookmark(None, "https://example.com/", "Example Domain", "a demo")
            .unwrap();
        assert!(created);
        db.set_tags(id, &["Web".into(), "web".into(), "demo".into()])
            .unwrap();
        assert_eq!(db.tags_for(id).unwrap(), vec!["demo", "web"]);

        let hits = db.search("exam").unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].tags, vec!["demo", "web"]);

        // second upsert should not duplicate
        let (id2, created2) = db
            .upsert_bookmark(None, "https://example.com/", "", "")
            .unwrap();
        assert_eq!(id, id2);
        assert!(!created2);
        assert_eq!(db.all_bookmarks().unwrap().len(), 1);
    }

    #[test]
    fn clamps_pathological_metadata() {
        let db = Db::open_memory().unwrap();
        let huge_title = "x".repeat(5000);
        let huge_tag = "t".repeat(200);
        let (id, _) = db
            .upsert_bookmark(None, "https://ex.com/", &huge_title, &"d".repeat(9000))
            .unwrap();
        // Control characters must never reach storage.
        db.set_tags(id, &[format!("a\nb,{huge_tag}"), "  Rust  ".into()])
            .unwrap();

        let bm = db.get_bookmark(id).unwrap().unwrap();
        assert_eq!(bm.title.chars().count(), MAX_TITLE);
        assert_eq!(bm.description.chars().count(), MAX_DESC);
        for t in &bm.tags {
            assert!(t.chars().count() <= MAX_TAG);
            assert!(!t.contains(['\n', ',']));
        }
        assert!(bm.tags.contains(&"rust".to_string()));
    }
}

#[cfg(test)]
mod rename_tests {
    use super::*;

    #[test]
    fn rename_folder_keeps_folder_and_contents() {
        let db = Db::open_memory().unwrap();
        let f = db.folder_for_path(&["Dev".into()]).unwrap().unwrap();
        db.upsert_bookmark(Some(f), "https://a.com/", "A", "")
            .unwrap();

        db.rename_folder(f, "Development").unwrap();

        let tree = db.folder_tree().unwrap();
        assert_eq!(tree.len(), 1, "folder must still exist after rename");
        assert_eq!(tree[0].folder.name, "Development");
        assert_eq!(db.bookmarks_in_folder(Some(f)).unwrap().len(), 1);
    }

    #[test]
    fn rename_empty_folder_keeps_it() {
        let db = Db::open_memory().unwrap();
        let f = db.folder_for_path(&["Empty".into()]).unwrap().unwrap();
        db.rename_folder(f, "Renamed").unwrap();
        let tree = db.folder_tree().unwrap();
        assert_eq!(tree.len(), 1, "empty folder must survive rename");
        assert_eq!(tree[0].folder.name, "Renamed");
    }

    #[test]
    fn rename_subfolder_keeps_nesting() {
        let db = Db::open_memory().unwrap();
        let parent = db.folder_for_path(&["Dev".into()]).unwrap().unwrap();
        let child = db
            .folder_for_path(&["Dev".into(), "Rust".into()])
            .unwrap()
            .unwrap();
        db.rename_folder(child, "Rustlang").unwrap();
        let tree = db.folder_tree().unwrap();
        assert_eq!(tree.len(), 2);
        let c = tree.iter().find(|n| n.folder.id == child).unwrap();
        assert_eq!(c.folder.name, "Rustlang");
        assert_eq!(c.folder.parent_id, Some(parent));
        assert_eq!(c.depth, 1);
    }
}
