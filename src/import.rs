//! Import bookmarks from browser export files.
//!
//! Supported formats (auto-detected):
//! - Netscape HTML (`bookmarks.html` from Firefox / Chrome / Edge / Safari)
//! - Chrome/Chromium/Brave/Edge JSON (`Bookmarks` file, has a `roots` object)
//! - Firefox JSON backup (`text/x-moz-place*` nodes)
//!
//! Folder structure is mirrored into real folders and browser tags are kept.
//! Every URL is run through [`crate::sanitize`], so dangerous entries (e.g.
//! `javascript:` bookmarklets) are dropped rather than imported.

use std::path::Path;

use anyhow::{Context, Result};
use serde_json::Value;

use crate::sanitize;
use crate::store::Store;

/// One bookmark to import, with its folder path (outermost first) and tags.
#[derive(Debug, Clone, Default)]
pub struct ImportItem {
    pub url: String,
    pub title: String,
    pub folders: Vec<String>,
    pub tags: Vec<String>,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct ImportStats {
    pub added: usize,
    pub updated: usize,
    pub skipped: usize,
    /// Items that errored (e.g. a network failure writing to linkding). The
    /// import continues past these rather than aborting the whole batch.
    pub failed: usize,
}

/// Parse a file into import items, auto-detecting the format.
pub fn parse_file(path: &Path) -> Result<Vec<ImportItem>> {
    let content =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    parse_str(&content)
}

/// Parse a string into import items, auto-detecting the format.
pub fn parse_str(content: &str) -> Result<Vec<ImportItem>> {
    let trimmed = content.trim_start();
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        let json: Value = serde_json::from_str(trimmed).context("parsing JSON bookmarks")?;
        Ok(parse_json(&json))
    } else {
        Ok(parse_netscape(content))
    }
}

/// Import items into the store inside a single bulk operation, invoking
/// `progress(done, total)` after each item. Individual failures (e.g. a network
/// hiccup writing one bookmark to linkding) are counted and skipped so one bad
/// entry never aborts a large import.
pub fn apply(
    store: &dyn Store,
    items: &[ImportItem],
    mut progress: impl FnMut(usize, usize),
) -> Result<ImportStats> {
    let mut stats = ImportStats::default();
    let total = items.len();
    store.begin_bulk()?;
    for (i, item) in items.iter().enumerate() {
        if import_one(store, item, &mut stats).is_err() {
            stats.failed += 1;
        }
        progress(i + 1, total);
    }
    store.commit_bulk()?;
    Ok(stats)
}

/// Import a single item, updating `stats`. Unsafe/unparsable URLs are skipped
/// (counted), not treated as errors.
fn import_one(store: &dyn Store, item: &ImportItem, stats: &mut ImportStats) -> Result<()> {
    let url = match sanitize::sanitize(&item.url) {
        Ok(u) => u,
        Err(_) => {
            stats.skipped += 1;
            return Ok(());
        }
    };
    let folder_id = store.folder_for_path(&item.folders)?;
    let (id, created) = store.upsert_bookmark(folder_id, &url, &item.title, "")?;
    if created {
        stats.added += 1;
    } else {
        stats.updated += 1;
    }
    if !item.tags.is_empty() {
        store.add_tags(id, &item.tags)?;
    }
    Ok(())
}

// ---- Netscape HTML ------------------------------------------------------

/// A tiny, tolerant scanner for the Netscape bookmark format. The format is not
/// valid XML, so instead of a DOM we walk tags in order, tracking folder depth
/// via `<DL>`/`</DL>` and folder names via the preceding `<H3>`.
fn parse_netscape(html: &str) -> Vec<ImportItem> {
    let mut items = Vec::new();
    let mut stack: Vec<Option<String>> = Vec::new();
    let mut pending: Option<String> = None;

    let mut i = 0;
    while let Some(lt) = html[i..].find('<') {
        let start = i + lt;
        let Some(gt_rel) = html[start..].find('>') else {
            break;
        };
        let end = start + gt_rel; // index of '>'
        let tag = &html[start + 1..end];
        let tag_lower = tag.trim_start().to_ascii_lowercase();

        let text_start = end + 1;
        let text_end = html[text_start..]
            .find('<')
            .map(|p| text_start + p)
            .unwrap_or(html.len());
        let text = html[text_start..text_end].trim();

        if tag_lower.starts_with("/dl") {
            stack.pop();
        } else if tag_lower.starts_with("dl") {
            stack.push(pending.take());
        } else if tag_lower.starts_with("h3") {
            pending = Some(decode_entities(text));
        } else if tag_lower == "a" || tag_lower.starts_with("a ") {
            if let Some(href) = attr(tag, "href") {
                let folders: Vec<String> = stack.iter().flatten().cloned().collect();
                let tags = attr(tag, "tags")
                    .map(|t| split_tags(&t))
                    .unwrap_or_default();
                items.push(ImportItem {
                    url: href,
                    title: decode_entities(text),
                    folders,
                    tags,
                });
            }
        }

        i = text_end;
    }
    items
}

/// Extract an attribute value from a raw tag body, case-insensitively.
fn attr(tag: &str, name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let needle = format!("{name}=");
    let pos = lower.find(&needle)? + needle.len();
    let rest = &tag[pos..];
    let bytes = rest.as_bytes();
    let (value, _) = match bytes.first() {
        Some(b'"') => {
            let end = rest[1..].find('"')? + 1;
            (&rest[1..end], end)
        }
        Some(b'\'') => {
            let end = rest[1..].find('\'')? + 1;
            (&rest[1..end], end)
        }
        _ => {
            let end = rest.find([' ', '\t', '\n', '>']).unwrap_or(rest.len());
            (&rest[..end], end)
        }
    };
    Some(decode_entities(value))
}

// ---- JSON (Chrome + Firefox) -------------------------------------------

fn parse_json(root: &Value) -> Vec<ImportItem> {
    let mut items = Vec::new();

    // Chrome/Chromium family: { "roots": { "bookmark_bar": {...}, ... } }
    if let Some(roots) = root.get("roots").and_then(Value::as_object) {
        for node in roots.values() {
            walk_chrome(node, &mut Vec::new(), &mut items);
        }
        return items;
    }

    // Firefox backup: nodes typed as text/x-moz-place*
    if root
        .get("type")
        .and_then(Value::as_str)
        .map(|t| t.contains("moz-place"))
        .unwrap_or(false)
    {
        walk_firefox(root, &mut Vec::new(), &mut items);
        return items;
    }

    // Fallback: a bare array of Chrome-like nodes.
    if let Some(arr) = root.as_array() {
        for node in arr {
            walk_chrome(node, &mut Vec::new(), &mut items);
        }
    }
    items
}

fn walk_chrome(node: &Value, path: &mut Vec<String>, out: &mut Vec<ImportItem>) {
    match node.get("type").and_then(Value::as_str) {
        Some("url") => {
            if let Some(url) = node.get("url").and_then(Value::as_str) {
                out.push(ImportItem {
                    url: url.to_string(),
                    title: node
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    folders: path.clone(),
                    tags: Vec::new(),
                });
            }
        }
        Some("folder") | None => {
            let name = node.get("name").and_then(Value::as_str);
            if let Some(name) = name {
                path.push(name.to_string());
            }
            if let Some(children) = node.get("children").and_then(Value::as_array) {
                for child in children {
                    walk_chrome(child, path, out);
                }
            }
            if name.is_some() {
                path.pop();
            }
        }
        _ => {}
    }
}

fn walk_firefox(node: &Value, path: &mut Vec<String>, out: &mut Vec<ImportItem>) {
    let ty = node.get("type").and_then(Value::as_str).unwrap_or("");
    if ty.contains("place-container") {
        let name = node
            .get("title")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        if let Some(name) = name {
            path.push(name.to_string());
        }
        if let Some(children) = node.get("children").and_then(Value::as_array) {
            for child in children {
                walk_firefox(child, path, out);
            }
        }
        if name.is_some() {
            path.pop();
        }
    } else if ty.contains("place") {
        if let Some(uri) = node.get("uri").and_then(Value::as_str) {
            let tags = node
                .get("tags")
                .and_then(Value::as_str)
                .map(split_tags)
                .unwrap_or_default();
            out.push(ImportItem {
                url: uri.to_string(),
                title: node
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                folders: path.clone(),
                tags,
            });
        }
    }
}

// ---- helpers ------------------------------------------------------------

fn split_tags(s: &str) -> Vec<String> {
    s.split(',')
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .collect()
}

/// Decode the handful of HTML entities that appear in bookmark exports.
fn decode_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let tail = &rest[amp..];
        let replaced = if let Some(semi) = tail.find(';') {
            let entity = &tail[1..semi];
            let ch = match entity {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" | "#39" => Some('\''),
                "nbsp" => Some(' '),
                _ => entity
                    .strip_prefix("#x")
                    .and_then(|h| u32::from_str_radix(h, 16).ok())
                    .or_else(|| entity.strip_prefix('#').and_then(|d| d.parse::<u32>().ok()))
                    .and_then(char::from_u32),
            };
            match ch {
                Some(c) => {
                    out.push(c);
                    Some(semi + 1)
                }
                None => None,
            }
        } else {
            None
        };
        match replaced {
            Some(consumed) => rest = &tail[consumed..],
            None => {
                out.push('&');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn netscape_preserves_structure_and_tags() {
        let html = r#"<!DOCTYPE NETSCAPE-Bookmark-file-1>
<DL><p>
    <DT><H3>Bookmarks Bar</H3>
    <DL><p>
        <DT><A HREF="https://rust-lang.org/" TAGS="rust,lang">Rust &amp; Co</A>
        <DT><H3>Nested</H3>
        <DL><p>
            <DT><A HREF="https://example.com/">Example</A>
        </DL><p>
    </DL><p>
</DL><p>"#;
        let items = parse_netscape(html);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].folders, vec!["Bookmarks Bar"]);
        assert_eq!(items[0].title, "Rust & Co");
        assert_eq!(items[0].tags, vec!["rust", "lang"]);
        assert_eq!(items[1].folders, vec!["Bookmarks Bar", "Nested"]);
    }

    #[test]
    fn chrome_json() {
        let json = serde_json::json!({
            "roots": {
                "bookmark_bar": {
                    "type": "folder", "name": "Bookmarks Bar",
                    "children": [
                        { "type": "url", "name": "Ex", "url": "https://example.com/" },
                        { "type": "folder", "name": "Dev", "children": [
                            { "type": "url", "name": "GH", "url": "https://github.com/" }
                        ]}
                    ]
                }
            }
        });
        let items = parse_json(&json);
        assert_eq!(items.len(), 2);
        assert_eq!(items[1].folders, vec!["Bookmarks Bar", "Dev"]);
        assert_eq!(items[1].url, "https://github.com/");
    }

    #[test]
    fn firefox_json() {
        let json = serde_json::json!({
            "type": "text/x-moz-place-container", "title": "",
            "children": [
                { "type": "text/x-moz-place-container", "title": "Toolbar", "children": [
                    { "type": "text/x-moz-place", "title": "Ex", "uri": "https://example.com/", "tags": "a, b" }
                ]}
            ]
        });
        let items = parse_json(&json);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].folders, vec!["Toolbar"]);
        assert_eq!(items[0].tags, vec!["a", "b"]);
    }
}
