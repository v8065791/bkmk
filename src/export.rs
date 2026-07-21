//! Export the whole collection to a portable file.
//!
//! Two formats, both of which the [`crate::import`] parser reads back losslessly
//! (folders *and* tags):
//! - **Netscape HTML** — the universal browser interchange format (`.html`).
//! - **Firefox JSON** — `text/x-moz-place*` nodes (`.json`).
//!
//! Folder structure is emitted as nested `<H3>`/`<DL>` (HTML) or nested
//! place-containers (JSON); tags ride along as the `TAGS="a,b"` attribute /
//! `tags` field.

use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context, Result};
use serde_json::{json, Value};

use crate::model::FolderNode;
use crate::store::Store;

/// Export to `path`, choosing the format from its extension (`.json` → Firefox
/// JSON, anything else → Netscape HTML).
pub fn to_file(store: &dyn Store, path: &Path) -> Result<usize> {
    let json = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("json"));
    let (text, count) = if json {
        to_json(store)?
    } else {
        to_netscape(store)?
    };
    std::fs::write(path, text).with_context(|| format!("writing {}", path.display()))?;
    Ok(count)
}

/// Children of each folder, keyed by parent id (`None` = top level), in the
/// order `folder_tree` returned them.
fn children_map(tree: &[FolderNode]) -> HashMap<Option<i64>, Vec<&FolderNode>> {
    let mut map: HashMap<Option<i64>, Vec<&FolderNode>> = HashMap::new();
    for node in tree {
        map.entry(node.folder.parent_id).or_default().push(node);
    }
    map
}

// ---- Netscape HTML ------------------------------------------------------

pub fn to_netscape(store: &dyn Store) -> Result<(String, usize)> {
    let tree = store.folder_tree()?;
    let kids = children_map(&tree);
    let mut out = String::from(
        "<!DOCTYPE NETSCAPE-Bookmark-file-1>\n\
         <META HTTP-EQUIV=\"Content-Type\" CONTENT=\"text/html; charset=UTF-8\">\n\
         <TITLE>Bookmarks</TITLE>\n<H1>Bookmarks</H1>\n<DL><p>\n",
    );
    let mut count = 0;
    // Unfiled bookmarks sit at the root, before the folders.
    write_bookmarks(store, None, 1, &mut out, &mut count)?;
    write_folders_html(store, None, 1, &kids, &mut out, &mut count)?;
    out.push_str("</DL><p>\n");
    Ok((out, count))
}

fn write_folders_html(
    store: &dyn Store,
    parent: Option<i64>,
    depth: usize,
    kids: &HashMap<Option<i64>, Vec<&FolderNode>>,
    out: &mut String,
    count: &mut usize,
) -> Result<()> {
    let indent = "    ".repeat(depth);
    for node in kids.get(&parent).into_iter().flatten() {
        out.push_str(&format!(
            "{indent}<DT><H3>{}</H3>\n{indent}<DL><p>\n",
            escape(&node.folder.name)
        ));
        write_bookmarks(store, Some(node.folder.id), depth + 1, out, count)?;
        write_folders_html(store, Some(node.folder.id), depth + 1, kids, out, count)?;
        out.push_str(&format!("{indent}</DL><p>\n"));
    }
    Ok(())
}

fn write_bookmarks(
    store: &dyn Store,
    folder: Option<i64>,
    depth: usize,
    out: &mut String,
    count: &mut usize,
) -> Result<()> {
    let indent = "    ".repeat(depth);
    for b in store.bookmarks_in_folder(folder)? {
        let tags = if b.tags.is_empty() {
            String::new()
        } else {
            format!(" TAGS=\"{}\"", escape(&b.tags.join(",")))
        };
        out.push_str(&format!(
            "{indent}<DT><A HREF=\"{}\"{tags}>{}</A>\n",
            escape(&b.url),
            escape(b.label())
        ));
        *count += 1;
    }
    Ok(())
}

fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(c),
        }
    }
    out
}

// ---- Firefox JSON -------------------------------------------------------

pub fn to_json(store: &dyn Store) -> Result<(String, usize)> {
    let tree = store.folder_tree()?;
    let kids = children_map(&tree);
    let mut count = 0;
    let mut root_children = bookmark_nodes(store, None, &mut count)?;
    root_children.extend(folder_nodes_json(store, None, &kids, &mut count)?);
    let root = json!({
        "type": "text/x-moz-place-container",
        "title": "",
        "children": root_children,
    });
    let text = serde_json::to_string_pretty(&root).context("serialising export JSON")?;
    Ok((text, count))
}

fn folder_nodes_json(
    store: &dyn Store,
    parent: Option<i64>,
    kids: &HashMap<Option<i64>, Vec<&FolderNode>>,
    count: &mut usize,
) -> Result<Vec<Value>> {
    let mut out = Vec::new();
    for node in kids.get(&parent).into_iter().flatten() {
        let mut children = bookmark_nodes(store, Some(node.folder.id), count)?;
        children.extend(folder_nodes_json(store, Some(node.folder.id), kids, count)?);
        out.push(json!({
            "type": "text/x-moz-place-container",
            "title": node.folder.name,
            "children": children,
        }));
    }
    Ok(out)
}

fn bookmark_nodes(store: &dyn Store, folder: Option<i64>, count: &mut usize) -> Result<Vec<Value>> {
    let mut out = Vec::new();
    for b in store.bookmarks_in_folder(folder)? {
        out.push(json!({
            "type": "text/x-moz-place",
            "uri": b.url,
            "title": b.label(),
            "tags": b.tags.join(","),
        }));
        *count += 1;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;
    use crate::import;

    fn sample() -> Db {
        let db = Db::open_memory().unwrap();
        let f = db.folder_for_path(&["Dev".into(), "Rust".into()]).unwrap();
        let (id, _) = db
            .upsert_bookmark(f, "https://www.rust-lang.org/", "Rust", "")
            .unwrap();
        db.set_tags(id, &["lang".into(), "systems".into()]).unwrap();
        db.upsert_bookmark(None, "https://example.com/", "Ex", "")
            .unwrap();
        db
    }

    fn assert_round_trip(items: &[import::ImportItem]) {
        assert_eq!(items.len(), 2);
        let rust = items
            .iter()
            .find(|i| i.url.contains("rust-lang"))
            .expect("rust bookmark present");
        assert_eq!(rust.folders, vec!["Dev", "Rust"]);
        let mut tags = rust.tags.clone();
        tags.sort();
        assert_eq!(tags, vec!["lang", "systems"]);
    }

    #[test]
    fn netscape_round_trips_folders_and_tags() {
        let db = sample();
        let (html, count) = to_netscape(&db).unwrap();
        assert_eq!(count, 2);
        assert_round_trip(&import::parse_str(&html).unwrap());
    }

    #[test]
    fn json_round_trips_folders_and_tags() {
        let db = sample();
        let (text, count) = to_json(&db).unwrap();
        assert_eq!(count, 2);
        assert_round_trip(&import::parse_str(&text).unwrap());
    }
}
