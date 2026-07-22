//! Read bookmarks straight out of an installed browser's own profile,
//! without requiring the user to export first (buku's "auto-import").
//!
//! # Safety model
//!
//! Firefox keeps its bookmarks in a live sqlite database (`places.sqlite`)
//! that a running browser may hold open mid-write, in WAL mode. We never open
//! that file directly: [`stage_copy`] copies it (plus any `-wal`/`-shm`
//! sidecar) into a private, freshly created staging directory first, and
//! every read happens against that copy through a **read-only** connection.
//! The original is only ever touched by [`std::fs::copy`] — a live Firefox
//! process can keep running throughout with no lock contention and no risk
//! of corrupting its database. The staging directory is removed as soon as
//! the read finishes, success or error alike ([`Staging`]'s `Drop`).
//!
//! The Chromium family (Chrome/Chromium/Brave/Edge) stores bookmarks as a
//! plain JSON file in exactly the format browsers *export*, so those go
//! straight through the existing [`crate::import`] parser — no new format to
//! support, and (being JSON, not a live database) no staging needed.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags};

use crate::import::ImportItem;

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Browser {
    Firefox,
    Chrome,
    Chromium,
    Brave,
    Edge,
}

impl Browser {
    pub fn name(self) -> &'static str {
        match self {
            Browser::Firefox => "Firefox",
            Browser::Chrome => "Chrome",
            Browser::Chromium => "Chromium",
            Browser::Brave => "Brave",
            Browser::Edge => "Edge",
        }
    }
}

/// Locate the bookmarks source for `browser`: a `places.sqlite` file for
/// Firefox, a `Bookmarks` JSON file for the Chromium family. `profile`
/// overrides auto-detection when given explicitly (either the profile
/// directory, or the bookmarks file itself).
pub fn locate(browser: Browser, profile: Option<&Path>) -> Result<PathBuf> {
    if let Some(p) = profile {
        return Ok(resolve_profile_file(browser, p));
    }
    match browser {
        Browser::Firefox => firefox_default_profile(),
        Browser::Chrome => Ok(chrome_family_default("google-chrome")),
        Browser::Chromium => Ok(chrome_family_default("chromium")),
        Browser::Brave => Ok(chrome_family_default("BraveSoftware/Brave-Browser")),
        Browser::Edge => Ok(chrome_family_default("microsoft-edge")),
    }
}

/// Read bookmarks out of `source`. Dispatches on `browser`, not the file
/// extension: Firefox's `places.sqlite` needs the safe-copy sqlite reader
/// below, everything else reuses the existing export-format parser.
pub fn read(browser: Browser, source: &Path) -> Result<Vec<ImportItem>> {
    match browser {
        Browser::Firefox => read_firefox(source),
        _ => crate::import::parse_file(source),
    }
}

/// If `profile` already names the expected bookmarks file, use it as-is;
/// otherwise treat it as a profile/user-data directory and append the name.
fn resolve_profile_file(browser: Browser, profile: &Path) -> PathBuf {
    let expected = match browser {
        Browser::Firefox => "places.sqlite",
        _ => "Bookmarks",
    };
    if profile.file_name().and_then(|n| n.to_str()) == Some(expected) {
        profile.to_path_buf()
    } else {
        profile.join(expected)
    }
}

fn chrome_family_default(config_subdir: &str) -> PathBuf {
    let home = dirs::home_dir().unwrap_or_default();
    home.join(".config")
        .join(config_subdir)
        .join("Default/Bookmarks")
}

/// Firefox's profile root, wherever this system actually keeps it. Upstream
/// Firefox has always used `~/.mozilla/firefox`, but some distro packaging
/// relocates it under `~/.config/mozilla/firefox` for XDG compliance — try
/// both and use whichever actually has a `profiles.ini`.
fn firefox_profiles_root() -> Result<PathBuf> {
    let home = dirs::home_dir().context("could not determine home directory")?;
    for candidate in [
        home.join(".mozilla/firefox"),
        home.join(".config/mozilla/firefox"),
    ] {
        if candidate.join("profiles.ini").is_file() {
            return Ok(candidate);
        }
    }
    anyhow::bail!(
        "no Firefox profiles.ini found under ~/.mozilla/firefox or ~/.config/mozilla/firefox \
         (pass --profile to point at one explicitly)"
    )
}

/// Resolve Firefox's default profile via `profiles.ini`, mirroring Firefox's
/// own selection order: an `[InstallXXXX]` section's `Default` (the profile
/// path directly) wins if present, otherwise the `[ProfileN]` section with
/// `Default=1`.
fn firefox_default_profile() -> Result<PathBuf> {
    let base = firefox_profiles_root()?;
    let ini_path = base.join("profiles.ini");
    let text = std::fs::read_to_string(&ini_path)
        .with_context(|| format!("reading {}", ini_path.display()))?;
    let sections = parse_ini_sections(&text);

    let install_default = sections
        .iter()
        .filter(|(name, _)| name.starts_with("Install"))
        .find_map(|(_, kv)| kv.get("Default").cloned());
    let profile_default = sections
        .iter()
        .filter(|(name, _)| name.starts_with("Profile"))
        .find(|(_, kv)| kv.get("Default").map(String::as_str) == Some("1"))
        .and_then(|(_, kv)| kv.get("Path").cloned());

    let rel = install_default
        .or(profile_default)
        .context("no default Firefox profile found in profiles.ini")?;
    Ok(base.join(rel).join("places.sqlite"))
}

/// Minimal `.ini` parser: enough for `profiles.ini`'s `[Section]` /
/// `key=value` shape, nothing more (no quoting, no continuation lines).
fn parse_ini_sections(text: &str) -> Vec<(String, HashMap<String, String>)> {
    let mut sections = Vec::new();
    let mut current_name: Option<String> = None;
    let mut current_map = HashMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with(';') || line.starts_with('#') {
            continue;
        }
        if let Some(name) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            if let Some(prev) = current_name.take() {
                sections.push((prev, std::mem::take(&mut current_map)));
            }
            current_name = Some(name.to_string());
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            current_map.insert(k.trim().to_string(), v.trim().to_string());
        }
    }
    if let Some(prev) = current_name {
        sections.push((prev, current_map));
    }
    sections
}

// ---- Firefox: safe-copy sqlite reader -----------------------------------

/// A private copy of a live sqlite database (plus `-wal`/`-shm` sidecars, if
/// present), so it can be opened read-only without ever touching the
/// original file's handle — Firefox may hold it open and mid-write. Removes
/// its staging directory on drop, whether the read that follows succeeds or
/// fails.
struct Staging {
    dir: PathBuf,
    db_name: String,
}

impl Staging {
    fn db_path(&self) -> PathBuf {
        self.dir.join(&self.db_name)
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Append `suffix` to a whole file name (not [`Path::with_extension`], which
/// would replace `.sqlite` instead of appending after it).
fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(suffix);
    PathBuf::from(s)
}

fn restrict_to_owner(dir: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    let _ = dir;
}

fn stage_copy(source: &Path, base: &Path) -> Result<Staging> {
    let db_name = source
        .file_name()
        .context("source has no file name")?
        .to_string_lossy()
        .into_owned();

    std::fs::create_dir_all(base).with_context(|| format!("creating {}", base.display()))?;
    static NEXT_STAGE: AtomicU64 = AtomicU64::new(0);
    let base = base.join(format!(
        "tmp-import-{}-{}",
        std::process::id(),
        NEXT_STAGE.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir(&base).with_context(|| format!("creating {}", base.display()))?;
    restrict_to_owner(&base);

    std::fs::copy(source, base.join(&db_name))
        .with_context(|| format!("copying {}", source.display()))?;
    // -wal/-shm carry not-yet-checkpointed writes. Copying them alongside the
    // main file (best-effort — their absence just means nothing is pending)
    // lets sqlite replay the WAL on open exactly as it would for the live
    // database, without ever opening the live file itself.
    for suffix in ["-wal", "-shm"] {
        let side = sidecar(source, suffix);
        if side.exists() {
            let _ = std::fs::copy(&side, sidecar(&base.join(&db_name), suffix));
        }
    }

    Ok(Staging { dir: base, db_name })
}

fn read_firefox(source: &Path) -> Result<Vec<ImportItem>> {
    let base = crate::config::data_dir()?;
    let staging = stage_copy(source, &base)?;
    read_places_db(&staging.db_path())
}

/// One row of `moz_bookmarks`: `type` is 1=bookmark, 2=folder, 3=separator;
/// `fk` is the referenced `moz_places.id` for bookmark rows.
struct BmRow {
    id: i64,
    kind: i64,
    place_id: Option<i64>,
    parent: Option<i64>,
    title: Option<String>,
    guid: String,
}

fn read_places_db(path: &Path) -> Result<Vec<ImportItem>> {
    // Read-only, no implicit CREATE: this connection must never be able to
    // write, even by accident. It only ever touches our own private copy,
    // but the flag is cheap insurance regardless.
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("opening {}", path.display()))?;

    let mut stmt = conn.prepare("SELECT id, type, fk, parent, title, guid FROM moz_bookmarks")?;
    let rows: Vec<BmRow> = stmt
        .query_map([], |r| {
            Ok(BmRow {
                id: r.get(0)?,
                kind: r.get(1)?,
                place_id: r.get(2)?,
                parent: r.get(3)?,
                title: r.get(4)?,
                guid: r.get(5)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;

    // Only fetch the places actually referenced by a bookmark row — moz_places
    // also holds plain browsing history, which can dwarf the bookmark set.
    let place_ids: BTreeSet<i64> = rows
        .iter()
        .filter_map(|r| if r.kind == 1 { r.place_id } else { None })
        .collect();
    let mut urls: HashMap<i64, String> = HashMap::new();
    if !place_ids.is_empty() {
        // `id_list` is built from this database's own integer primary keys,
        // never from user input, so splicing it into the query text carries
        // no injection risk — and sqlite has no bind-list syntax for IN (...).
        let id_list = place_ids
            .iter()
            .map(i64::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!("SELECT id, url FROM moz_places WHERE id IN ({id_list})");
        let mut stmt = conn.prepare(&sql)?;
        for row in stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))? {
            let (id, url) = row?;
            urls.insert(id, url);
        }
    }

    let mut children: HashMap<Option<i64>, Vec<&BmRow>> = HashMap::new();
    for r in &rows {
        children.entry(r.parent).or_default().push(r);
    }

    // Firefox implements tags as a folder tree: a "tags" root, one
    // sub-folder per tag (folder title = tag name), and inside each a
    // bookmark entry that just re-points (via `fk`) at the tagged page.
    // Build place_id -> [tag name] from that structure so those folders
    // never get walked as real folders below.
    let tags_root = rows.iter().find(|r| r.guid == "tags________").map(|r| r.id);
    let mut tags_by_place: HashMap<i64, Vec<String>> = HashMap::new();
    if let Some(tags_root) = tags_root {
        for tag_folder in children.get(&Some(tags_root)).into_iter().flatten() {
            let Some(tag_name) = tag_folder
                .title
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            for entry in children.get(&Some(tag_folder.id)).into_iter().flatten() {
                if let Some(place_id) = entry.place_id {
                    tags_by_place
                        .entry(place_id)
                        .or_default()
                        .push(tag_name.to_string());
                }
            }
        }
    }

    // Walk from the real user-visible roots (names match Firefox's own UI
    // labels), giving each a folder in bkmk rather than flattening four
    // distinct origins together. The tags root is deliberately excluded —
    // its "folders" are the tag index above, not places to file a bookmark.
    const ROOTS: &[(&str, &str)] = &[
        ("menu________", "Bookmarks Menu"),
        ("toolbar_____", "Bookmarks Toolbar"),
        ("unfiled_____", "Other Bookmarks"),
        ("mobile______", "Mobile Bookmarks"),
    ];
    let mut items = Vec::new();
    for (guid, label) in ROOTS {
        if let Some(root) = rows.iter().find(|r| r.guid == *guid) {
            let mut path = vec![(*label).to_string()];
            walk(
                root.id,
                &mut path,
                &children,
                &urls,
                &tags_by_place,
                &mut items,
            );
        }
    }
    Ok(items)
}

fn walk(
    id: i64,
    path: &mut Vec<String>,
    children: &HashMap<Option<i64>, Vec<&BmRow>>,
    urls: &HashMap<i64, String>,
    tags_by_place: &HashMap<i64, Vec<String>>,
    out: &mut Vec<ImportItem>,
) {
    for child in children.get(&Some(id)).into_iter().flatten() {
        match child.kind {
            2 => {
                let name = child.title.as_deref().unwrap_or("").trim();
                if name.is_empty() {
                    walk(child.id, path, children, urls, tags_by_place, out);
                } else {
                    path.push(name.to_string());
                    walk(child.id, path, children, urls, tags_by_place, out);
                    path.pop();
                }
            }
            1 => {
                if let Some(url) = child.place_id.and_then(|pid| urls.get(&pid)) {
                    out.push(ImportItem {
                        url: url.clone(),
                        title: child.title.clone().unwrap_or_default(),
                        folders: path.clone(),
                        tags: child
                            .place_id
                            .and_then(|pid| tags_by_place.get(&pid))
                            .cloned()
                            .unwrap_or_default(),
                    });
                }
            }
            _ => {} // separators (3) carry nothing to import
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    /// Build a minimal places.sqlite with the handful of columns bkmk reads:
    /// a menu bookmark, a nested folder with a tagged bookmark, and the
    /// tags-root structure Firefox uses to store tags.
    fn synthetic_places(path: &Path) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE moz_bookmarks (id INTEGER PRIMARY KEY, type INTEGER, fk INTEGER, parent INTEGER, title TEXT, guid TEXT);
             CREATE TABLE moz_places (id INTEGER PRIMARY KEY, url TEXT);",
        )
        .unwrap();

        conn.execute(
            "INSERT INTO moz_places VALUES (1, 'https://example.com/')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO moz_places VALUES (2, 'https://rust-lang.org/')",
            [],
        )
        .unwrap();

        conn.execute(
            "INSERT INTO moz_bookmarks VALUES (1, 2, NULL, NULL, 'root', 'root________')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO moz_bookmarks VALUES (2, 2, NULL, 1, 'menu', 'menu________')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO moz_bookmarks VALUES (3, 2, NULL, 1, 'toolbar', 'toolbar_____')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO moz_bookmarks VALUES (4, 2, NULL, 1, 'unfiled', 'unfiled_____')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO moz_bookmarks VALUES (5, 2, NULL, 1, 'mobile', 'mobile______')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO moz_bookmarks VALUES (6, 2, NULL, 1, 'tags', 'tags________')",
            [],
        )
        .unwrap();

        // a bookmark directly under the menu
        conn.execute(
            "INSERT INTO moz_bookmarks VALUES (10, 1, 1, 2, 'Example', 'bookmark0001')",
            [],
        )
        .unwrap();
        // a sub-folder under the menu with a bookmark inside
        conn.execute(
            "INSERT INTO moz_bookmarks VALUES (11, 2, NULL, 2, 'Dev', 'folder00001a')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO moz_bookmarks VALUES (12, 1, 2, 11, 'Rust', 'bookmark0002')",
            [],
        )
        .unwrap();

        // a "rust" tag on the Rust bookmark (place id 2): a folder under the
        // tags root, containing an entry that re-points at the same place.
        conn.execute(
            "INSERT INTO moz_bookmarks VALUES (20, 2, NULL, 6, 'rust', 'tagfolder001')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO moz_bookmarks VALUES (21, 1, 2, 20, 'Rust', 'tagentry0001')",
            [],
        )
        .unwrap();
    }

    fn scratch_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "bkmk-browsers-test-{}-{}",
            std::process::id(),
            name
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn reads_folders_bookmarks_and_tags_from_synthetic_places_db() {
        let dir = scratch_dir("read");
        let db_path = dir.join("places.sqlite");
        synthetic_places(&db_path);

        let items = read_places_db(&db_path).unwrap();
        assert_eq!(items.len(), 2);

        let example = items
            .iter()
            .find(|i| i.url == "https://example.com/")
            .unwrap();
        assert_eq!(example.folders, vec!["Bookmarks Menu"]);
        assert!(example.tags.is_empty());

        let rust = items
            .iter()
            .find(|i| i.url == "https://rust-lang.org/")
            .unwrap();
        assert_eq!(rust.folders, vec!["Bookmarks Menu", "Dev"]);
        assert_eq!(rust.tags, vec!["rust"]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_never_writes_to_the_source_file_and_stages_privately() {
        let dir = scratch_dir("stage");
        let source = dir.join("places.sqlite");
        synthetic_places(&source);
        let before = std::fs::read(&source).unwrap();

        let base = dir.join("staging");
        let staging = stage_copy(&source, &base).unwrap();
        let items = read_places_db(&staging.db_path()).unwrap();
        assert_eq!(items.len(), 2);
        let staged_dir = staging.dir.clone();
        drop(staging);

        let after = std::fs::read(&source).unwrap();
        assert_eq!(before, after, "source file must be byte-for-byte unchanged");
        assert!(!staged_dir.exists(), "staging dir must be removed on drop");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_default_profile_from_install_section() {
        let ini = "[Install4F96D1932A9F858E]\nDefault=5gsns4az.default-release\nLocked=1\n\n\
                   [Profile1]\nName=Default User\nIsRelative=1\nPath=nousylu3.Default User\n\n\
                   [Profile0]\nName=default-release\nIsRelative=1\nPath=5gsns4az.default-release\nDefault=1\n";
        let sections = parse_ini_sections(ini);
        let install_default = sections
            .iter()
            .filter(|(name, _)| name.starts_with("Install"))
            .find_map(|(_, kv)| kv.get("Default").cloned());
        assert_eq!(install_default.as_deref(), Some("5gsns4az.default-release"));
    }
}
