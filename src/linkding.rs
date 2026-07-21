//! linkding REST backend.
//!
//! [linkding](https://github.com/sissbruecker/linkding) is a self-hosted,
//! tag-based bookmark server that ships an official browser extension and an
//! installable PWA. Pointing this TUI at a linkding instance lets the terminal,
//! the browser extension and the phone all share one store.
//!
//! # Folders on a tag-only backend
//!
//! linkding has no folders — only a flat tag set that it **lowercases** and
//! that may not contain spaces. We encode this app's folder hierarchy into a
//! single reserved tag per bookmark:
//!
//! ```text
//!   folder.music        ->  folder "music"
//!   folder.music.rock   ->  "rock", nested under "music"
//! ```
//!
//! `folder.` is the reserved prefix; `.` separates nesting levels. Only the
//! **leaf** tag is stored — parent folders are rebuilt client-side — so a
//! bookmark in music/rock carries just `folder.music.rock`. Any tag *without*
//! the prefix is a normal user tag. Because linkding lowercases tags and
//! forbids spaces, folder names round-trip as slugs (e.g. "My Music" -> "my-music").

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};

use crate::db::normalize_tag;
use crate::model::{Bookmark, Folder, FolderNode};
use crate::store::Store;

// ---- folder <-> tag codec ----------------------------------------------

/// Reserved tag prefix that marks a folder path.
pub const FOLDER_PREFIX: &str = "folder.";
/// Nesting separator inside a folder tag.
const SEP: char = '.';

/// Slugify one folder-name segment so it survives linkding's tag rules
/// (lowercase, no spaces) and reserves `.` as our separator.
fn slug_segment(s: &str) -> String {
    s.trim()
        .to_lowercase()
        .chars()
        .filter_map(|c| match c {
            '.' => Some('_'), // reserve '.' for nesting
            c if c.is_whitespace() => Some('-'),
            c if c.is_control() => None,
            c => Some(c),
        })
        .collect()
}

/// Encode a folder path into its single linkding tag. `None` for the root.
pub fn encode_folder(path: &[String]) -> Option<String> {
    let segs: Vec<String> = path
        .iter()
        .map(|s| slug_segment(s))
        .filter(|s| !s.is_empty())
        .collect();
    if segs.is_empty() {
        return None;
    }
    Some(format!("{FOLDER_PREFIX}{}", segs.join(".")))
}

/// Decode a linkding tag into a folder path, or `None` for a normal tag.
pub fn decode_folder(tag: &str) -> Option<Vec<String>> {
    let rest = tag.strip_prefix(FOLDER_PREFIX)?;
    let segs: Vec<String> = rest
        .split(SEP)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect();
    if segs.is_empty() {
        None
    } else {
        Some(segs)
    }
}

/// True if a tag is a reserved folder tag rather than a user tag.
pub fn is_folder_tag(tag: &str) -> bool {
    tag.starts_with(FOLDER_PREFIX)
}

/// Split a linkding tag list into (folder path, user tags).
pub fn partition_tags(tags: &[String]) -> (Option<Vec<String>>, Vec<String>) {
    let mut folder = None;
    let mut user = Vec::new();
    for t in tags {
        match decode_folder(t) {
            // Keep the deepest folder tag if several are present.
            Some(path) => {
                if folder
                    .as_ref()
                    .map(|f: &Vec<String>| path.len() > f.len())
                    .unwrap_or(true)
                {
                    folder = Some(path);
                }
            }
            None => user.push(t.clone()),
        }
    }
    (folder, user)
}

// ---- REST client -------------------------------------------------------

/// A bookmark as returned by / sent to the linkding API. Only the fields we
/// use are modelled; unknown fields are ignored on read.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct LdBookmark {
    #[serde(default)]
    pub id: i64,
    pub url: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub description: String,
    /// linkding's scraped title, used as a fallback when `title` is blank.
    #[serde(default)]
    pub website_title: Option<String>,
    #[serde(default)]
    pub website_description: Option<String>,
    /// URL of the preview thumbnail linkding scraped, if the server has
    /// previews enabled. Used for automatic previews without re-scraping.
    #[serde(default)]
    pub preview_image_url: Option<String>,
    #[serde(default)]
    pub tag_names: Vec<String>,
}

impl LdBookmark {
    /// Best available title: explicit title, else linkding's scraped one.
    pub fn best_title(&self) -> String {
        if !self.title.trim().is_empty() {
            return self.title.clone();
        }
        self.website_title.clone().unwrap_or_default()
    }

    /// Best available description.
    pub fn best_description(&self) -> String {
        if !self.description.trim().is_empty() {
            return self.description.clone();
        }
        self.website_description.clone().unwrap_or_default()
    }
}

/// Write payload for creating a bookmark (no `id`).
#[derive(Debug, Serialize)]
struct CreateBookmark<'a> {
    url: &'a str,
    title: &'a str,
    description: &'a str,
    tag_names: &'a [String],
}

/// Partial payload for PATCH updates; unset fields are omitted.
#[derive(Debug, Default, Serialize)]
struct PatchBookmark {
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tag_names: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
struct Page<T> {
    #[serde(default)]
    count: i64,
    #[serde(default)]
    next: Option<String>,
    results: Vec<T>,
}

#[derive(Debug, Deserialize)]
struct CheckResponse {
    #[serde(default)]
    bookmark: Option<LdBookmark>,
}

/// A thin, blocking linkding API client.
pub struct Linkding {
    agent: ureq::Agent,
    base: String, // e.g. https://host/api
    token: String,
}

const PAGE_LIMIT: usize = 100;

impl Linkding {
    /// Build a client from a base URL (with or without a trailing `/api`) and
    /// an API token (from the linkding *Settings → Integrations* page).
    pub fn new(base_url: &str, token: &str) -> Result<Self> {
        let trimmed = base_url.trim().trim_end_matches('/');
        if trimmed.is_empty() {
            anyhow::bail!("linkding base URL is empty");
        }
        if token.trim().is_empty() {
            anyhow::bail!("linkding API token is empty");
        }
        let base = if trimmed.ends_with("/api") {
            trimmed.to_string()
        } else {
            format!("{trimmed}/api")
        };
        let mut cfg = ureq::Agent::config_builder()
            .user_agent("bkmk")
            .timeout_global(Some(Duration::from_secs(20)));
        // Self-hosted servers often use a self-signed certificate. Accepting
        // one is an explicit, opt-in decision — verification stays on by default.
        if std::env::var("BKMK_LINKDING_INSECURE").ok().as_deref() == Some("1") {
            cfg = cfg.tls_config(
                ureq::tls::TlsConfig::builder()
                    .disable_verification(true)
                    .build(),
            );
        }
        let agent: ureq::Agent = cfg.build().into();
        Ok(Self {
            agent,
            base,
            token: token.trim().to_string(),
        })
    }

    fn auth(&self) -> String {
        format!("Token {}", self.token)
    }

    /// Hostname of the configured server, used to scope the preview-image
    /// exception to the trusted host only.
    pub fn host(&self) -> Option<String> {
        let origin = self.base.strip_suffix("/api").unwrap_or(&self.base);
        url::Url::parse(origin)
            .ok()
            .and_then(|u| u.host_str().map(|h| h.to_string()))
    }

    /// Resolve a possibly-relative URL (linkding preview paths look like
    /// `/static/...`) against the server origin.
    pub fn absolute_url(&self, path: &str) -> String {
        if path.starts_with("http://") || path.starts_with("https://") {
            return path.to_string();
        }
        let origin = self.base.strip_suffix("/api").unwrap_or(&self.base);
        format!(
            "{}/{}",
            origin.trim_end_matches('/'),
            path.trim_start_matches('/')
        )
    }

    /// Verify connectivity + auth cheaply, returning the server's bookmark count.
    pub fn ping(&self) -> Result<i64> {
        let mut resp = self
            .agent
            .get(&format!("{}/bookmarks/?limit=1", self.base))
            .header("Authorization", &self.auth())
            .call()
            .context("connecting to linkding (is the URL reachable?)")?;
        let page: Page<LdBookmark> = resp
            .body_mut()
            .read_json()
            .context("decoding linkding response (is the token valid?)")?;
        Ok(page.count)
    }

    /// Fetch every bookmark, following pagination.
    pub fn list_all(&self) -> Result<Vec<LdBookmark>> {
        let mut out = Vec::new();
        let mut url = format!("{}/bookmarks/?limit={PAGE_LIMIT}&offset=0", self.base);
        loop {
            let mut resp = self
                .agent
                .get(&url)
                .header("Authorization", &self.auth())
                .call()
                .context("linkding: listing bookmarks")?;
            let page: Page<LdBookmark> = resp
                .body_mut()
                .read_json()
                .context("linkding: decoding bookmark list")?;
            out.extend(page.results);
            match page.next {
                Some(next) if !next.is_empty() => url = next,
                _ => break,
            }
        }
        Ok(out)
    }

    /// Full-text search via linkding's `q` parameter.
    pub fn search(&self, query: &str) -> Result<Vec<LdBookmark>> {
        let q = urlencode(query);
        let mut resp = self
            .agent
            .get(&format!(
                "{}/bookmarks/?limit={PAGE_LIMIT}&q={q}",
                self.base
            ))
            .header("Authorization", &self.auth())
            .call()
            .context("linkding: searching bookmarks")?;
        let page: Page<LdBookmark> = resp
            .body_mut()
            .read_json()
            .context("linkding: decoding search results")?;
        Ok(page.results)
    }

    /// Look up an existing bookmark by URL (linkding's `check` endpoint).
    pub fn find_by_url(&self, url: &str) -> Result<Option<LdBookmark>> {
        let mut resp = self
            .agent
            .get(&format!(
                "{}/bookmarks/check/?url={}",
                self.base,
                urlencode(url)
            ))
            .header("Authorization", &self.auth())
            .call()
            .context("linkding: checking url")?;
        let check: CheckResponse = resp
            .body_mut()
            .read_json()
            .context("linkding: decoding check response")?;
        Ok(check.bookmark)
    }

    /// Create a bookmark and return the server's canonical copy.
    pub fn create(
        &self,
        url: &str,
        title: &str,
        description: &str,
        tags: &[String],
    ) -> Result<LdBookmark> {
        let body = CreateBookmark {
            url,
            title,
            description,
            tag_names: tags,
        };
        let mut resp = self
            .agent
            .post(&format!("{}/bookmarks/", self.base))
            .header("Authorization", &self.auth())
            .send_json(&body)
            .context("linkding: creating bookmark")?;
        resp.body_mut()
            .read_json()
            .context("linkding: decoding created bookmark")
    }

    /// Replace a bookmark's full tag set (folder tag + user tags).
    pub fn set_tags(&self, id: i64, tags: Vec<String>) -> Result<()> {
        self.patch(
            id,
            PatchBookmark {
                tag_names: Some(tags),
                ..Default::default()
            },
        )
    }

    /// Update title/description.
    pub fn set_meta(&self, id: i64, title: &str, description: &str) -> Result<()> {
        self.patch(
            id,
            PatchBookmark {
                title: Some(title.to_string()),
                description: Some(description.to_string()),
                ..Default::default()
            },
        )
    }

    fn patch(&self, id: i64, body: PatchBookmark) -> Result<()> {
        self.agent
            .patch(&format!("{}/bookmarks/{id}/", self.base))
            .header("Authorization", &self.auth())
            .send_json(&body)
            .context("linkding: updating bookmark")?;
        Ok(())
    }

    /// Delete a bookmark.
    pub fn delete(&self, id: i64) -> Result<()> {
        self.agent
            .delete(&format!("{}/bookmarks/{id}/", self.base))
            .header("Authorization", &self.auth())
            .call()
            .context("linkding: deleting bookmark")?;
        Ok(())
    }
}

/// Minimal percent-encoding for query-string values (RFC 3986 unreserved set
/// is kept; everything else is escaped). Avoids pulling in another crate.
fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

// ---- Store adapter -----------------------------------------------------

/// A [`Store`] backed by a linkding server.
///
/// linkding has no folder identity, so we keep an in-memory cache of every
/// bookmark plus a registry that assigns each folder *path* a stable synthetic
/// `i64` id (derived deterministically from the sorted path set). The id-based
/// [`Store`] interface the TUI expects therefore works unchanged. The cache is
/// refreshed lazily on first use and kept in sync on every mutation.
///
/// Limitations vs the sqlite backend: an *empty* folder cannot persist on the
/// server (linkding folders exist only as tags on bookmarks), and preview
/// images are cached per session (the server does not store our local paths).
pub struct LinkdingStore {
    client: Linkding,
    cache: RefCell<Cache>,
}

#[derive(Default)]
struct Cache {
    loaded: bool,
    bookmarks: Vec<LdBookmark>,
    by_path: HashMap<Vec<String>, i64>,
    by_id: HashMap<i64, Vec<String>>,
    next_id: i64,
    /// Session-local preview image filenames, keyed by bookmark id.
    images: HashMap<i64, String>,
    /// Folder paths the user created that hold no bookmarks yet. linkding only
    /// materialises a folder as a tag *on a bookmark*, so without tracking
    /// these an empty folder would vanish on the next registry rebuild.
    virtual_paths: HashSet<Vec<String>>,
}

fn slug_path(path: &[String]) -> Vec<String> {
    path.iter()
        .map(|s| slug_segment(s))
        .filter(|s| !s.is_empty())
        .collect()
}

/// The folder path a bookmark lives in, if any (its deepest folder tag).
fn folder_path_of(b: &LdBookmark) -> Option<Vec<String>> {
    partition_tags(&b.tag_names).0
}

fn sort_bookmarks(v: &mut [Bookmark]) {
    v.sort_by(|a, b| {
        a.title
            .to_lowercase()
            .cmp(&b.title.to_lowercase())
            .then_with(|| a.url.cmp(&b.url))
    });
}

impl LinkdingStore {
    pub fn new(base_url: &str, token: &str) -> Result<Self> {
        Ok(Self {
            client: Linkding::new(base_url, token)?,
            cache: RefCell::new(Cache::default()),
        })
    }

    /// Fetch all bookmarks once and build the folder registry.
    fn ensure_loaded(&self) -> Result<()> {
        if self.cache.borrow().loaded {
            return Ok(());
        }
        let bookmarks = self.client.list_all()?;
        let mut c = self.cache.borrow_mut();
        c.bookmarks = bookmarks;
        Self::rebuild_folders(&mut c);
        c.loaded = true;
        Ok(())
    }

    /// Recompute the folder-path ⇄ id registry from the cached bookmarks.
    /// Ids are assigned by sorted path order, so they stay stable as long as the
    /// folder set is unchanged.
    fn rebuild_folders(c: &mut Cache) {
        let mut paths: HashSet<Vec<String>> = HashSet::new();
        for b in &c.bookmarks {
            if let Some(path) = folder_path_of(b) {
                for i in 1..=path.len() {
                    paths.insert(path[..i].to_vec());
                }
            }
        }
        // Keep folders the user created that have no bookmarks yet, so they do
        // not disappear when the registry is rebuilt (e.g. on rename).
        for p in &c.virtual_paths {
            for i in 1..=p.len() {
                paths.insert(p[..i].to_vec());
            }
        }
        let mut sorted: Vec<Vec<String>> = paths.into_iter().collect();
        sorted.sort();
        c.by_path.clear();
        c.by_id.clear();
        let mut id = 1i64;
        for p in sorted {
            c.by_path.insert(p.clone(), id);
            c.by_id.insert(id, p);
            id += 1;
        }
        c.next_id = id;
    }

    /// Register a folder path (and its ancestors) if absent, returning its id.
    fn register_path(c: &mut Cache, path: &[String]) -> i64 {
        for i in 1..path.len() {
            let anc = path[..i].to_vec();
            if !c.by_path.contains_key(&anc) {
                let id = c.next_id;
                c.next_id += 1;
                c.by_path.insert(anc.clone(), id);
                c.by_id.insert(id, anc);
            }
        }
        // Remember it as a user-created folder so an empty one survives rebuilds.
        c.virtual_paths.insert(path.to_vec());
        if let Some(&id) = c.by_path.get(path) {
            return id;
        }
        let id = c.next_id;
        c.next_id += 1;
        c.by_path.insert(path.to_vec(), id);
        c.by_id.insert(id, path.to_vec());
        id
    }

    fn path_for(&self, folder_id: Option<i64>) -> Result<Option<Vec<String>>> {
        match folder_id {
            None => Ok(None),
            Some(id) => self
                .cache
                .borrow()
                .by_id
                .get(&id)
                .cloned()
                .map(Some)
                .ok_or_else(|| anyhow!("unknown folder id {id}")),
        }
    }

    fn to_bookmark(c: &Cache, b: &LdBookmark) -> Bookmark {
        let (_, mut tags) = partition_tags(&b.tag_names);
        tags.sort();
        Bookmark {
            id: b.id,
            url: b.url.clone(),
            title: b.best_title(),
            description: b.best_description(),
            image_path: c.images.get(&b.id).cloned(),
            tags,
        }
    }

    /// Replace a bookmark's folder (keeping user tags) both server- and cache-side.
    fn retag_folder(&self, bookmark_id: i64, new_path: Option<&[String]>) -> Result<()> {
        let mut new_tags = {
            let c = self.cache.borrow();
            let b = c
                .bookmarks
                .iter()
                .find(|b| b.id == bookmark_id)
                .ok_or_else(|| anyhow!("unknown bookmark id {bookmark_id}"))?;
            partition_tags(&b.tag_names).1
        };
        if let Some(p) = new_path {
            if let Some(tag) = encode_folder(p) {
                new_tags.push(tag);
            }
        }
        self.client.set_tags(bookmark_id, new_tags.clone())?;
        if let Some(b) = self
            .cache
            .borrow_mut()
            .bookmarks
            .iter_mut()
            .find(|b| b.id == bookmark_id)
        {
            b.tag_names = new_tags;
        }
        Ok(())
    }

    /// Insert or replace a bookmark in the cache and refresh folders.
    fn merge_cache(&self, b: LdBookmark) {
        let mut c = self.cache.borrow_mut();
        if let Some(slot) = c.bookmarks.iter_mut().find(|x| x.id == b.id) {
            *slot = b;
        } else {
            c.bookmarks.push(b);
        }
        Self::rebuild_folders(&mut c);
    }
}

impl Store for LinkdingStore {
    fn folder_tree(&self) -> Result<Vec<FolderNode>> {
        self.ensure_loaded()?;
        let c = self.cache.borrow();
        let mut counts: HashMap<Vec<String>, i64> = HashMap::new();
        for b in &c.bookmarks {
            if let Some(p) = folder_path_of(b) {
                *counts.entry(p).or_default() += 1;
            }
        }
        let mut paths: Vec<(&Vec<String>, i64)> = c.by_id.iter().map(|(id, p)| (p, *id)).collect();
        paths.sort_by(|a, b| a.0.cmp(b.0)); // pre-order DFS
        let mut out = Vec::new();
        for (path, id) in paths {
            let depth = path.len() - 1;
            let parent_id = if path.len() > 1 {
                c.by_path.get(&path[..path.len() - 1]).copied()
            } else {
                None
            };
            out.push(FolderNode {
                folder: Folder {
                    id,
                    parent_id,
                    name: path.last().cloned().unwrap_or_default(),
                },
                depth,
                direct_count: counts.get(path).copied().unwrap_or(0),
            });
        }
        Ok(out)
    }

    fn folder_for_path(&self, path: &[String]) -> Result<Option<i64>> {
        self.ensure_loaded()?;
        let slug = slug_path(path);
        if slug.is_empty() {
            return Ok(None);
        }
        Ok(Some(Self::register_path(
            &mut self.cache.borrow_mut(),
            &slug,
        )))
    }

    fn create_folder(&self, parent_id: Option<i64>, name: &str) -> Result<i64> {
        self.ensure_loaded()?;
        let mut path = self.path_for(parent_id)?.unwrap_or_default();
        let seg = slug_segment(name);
        if seg.is_empty() {
            anyhow::bail!("empty folder name");
        }
        path.push(seg);
        Ok(Self::register_path(&mut self.cache.borrow_mut(), &path))
    }

    fn rename_folder(&self, id: i64, name: &str) -> Result<()> {
        self.ensure_loaded()?;
        let old_path = self
            .path_for(Some(id))?
            .ok_or_else(|| anyhow!("unknown folder id {id}"))?;
        let seg = slug_segment(name);
        if seg.is_empty() {
            anyhow::bail!("empty folder name");
        }
        let mut new_path = old_path.clone();
        let Some(last) = new_path.last_mut() else {
            anyhow::bail!("folder id {id} resolves to an empty path");
        };
        *last = seg;

        let affected: Vec<(i64, Vec<String>)> = {
            let c = self.cache.borrow();
            c.bookmarks
                .iter()
                .filter_map(|b| {
                    let fp = folder_path_of(b)?;
                    (fp.len() >= old_path.len() && fp[..old_path.len()] == old_path[..])
                        .then_some((b.id, fp))
                })
                .collect()
        };
        for (bid, fp) in &affected {
            let mut np = new_path.clone();
            np.extend_from_slice(&fp[old_path.len()..]);
            self.retag_folder(*bid, Some(&np))?;
        }
        {
            let mut c = self.cache.borrow_mut();
            // Re-point any bookmark-less folders in the renamed subtree, and
            // make sure the folder itself survives even if it was empty.
            let moved: Vec<(Vec<String>, Vec<String>)> = c
                .virtual_paths
                .iter()
                .filter(|p| p.len() >= old_path.len() && p[..old_path.len()] == old_path[..])
                .map(|p| {
                    let mut np = new_path.clone();
                    np.extend_from_slice(&p[old_path.len()..]);
                    (p.clone(), np)
                })
                .collect();
            for (old, new) in moved {
                c.virtual_paths.remove(&old);
                c.virtual_paths.insert(new);
            }
            c.virtual_paths.insert(new_path.clone());
            Self::rebuild_folders(&mut c);
        }
        Ok(())
    }

    fn delete_folder(&self, id: i64) -> Result<()> {
        self.ensure_loaded()?;
        let path = match self.path_for(Some(id))? {
            Some(p) => p,
            None => return Ok(()),
        };
        let affected: Vec<i64> = {
            let c = self.cache.borrow();
            c.bookmarks
                .iter()
                .filter_map(|b| {
                    let fp = folder_path_of(b)?;
                    (fp.len() >= path.len() && fp[..path.len()] == path[..]).then_some(b.id)
                })
                .collect()
        };
        for bid in affected {
            self.retag_folder(bid, None)?; // subtree bookmarks become unfiled
        }
        {
            let mut c = self.cache.borrow_mut();
            // Drop the deleted subtree's bookmark-less folders too.
            c.virtual_paths
                .retain(|p| !(p.len() >= path.len() && p[..path.len()] == path[..]));
            Self::rebuild_folders(&mut c);
        }
        Ok(())
    }

    fn all_bookmarks(&self) -> Result<Vec<Bookmark>> {
        self.ensure_loaded()?;
        let c = self.cache.borrow();
        let mut v: Vec<Bookmark> = c
            .bookmarks
            .iter()
            .map(|b| Self::to_bookmark(&c, b))
            .collect();
        sort_bookmarks(&mut v);
        Ok(v)
    }

    fn bookmarks_in_folder(&self, folder_id: Option<i64>) -> Result<Vec<Bookmark>> {
        self.ensure_loaded()?;
        let target = self.path_for(folder_id)?;
        let c = self.cache.borrow();
        let mut v: Vec<Bookmark> = c
            .bookmarks
            .iter()
            .filter(|b| folder_path_of(b) == target)
            .map(|b| Self::to_bookmark(&c, b))
            .collect();
        sort_bookmarks(&mut v);
        Ok(v)
    }

    fn bookmarks_with_tag(&self, tag: &str) -> Result<Vec<Bookmark>> {
        self.ensure_loaded()?;
        let want = normalize_tag(tag);
        let c = self.cache.borrow();
        let mut v: Vec<Bookmark> = c
            .bookmarks
            .iter()
            .filter(|b| {
                partition_tags(&b.tag_names)
                    .1
                    .iter()
                    .any(|t| normalize_tag(t) == want)
            })
            .map(|b| Self::to_bookmark(&c, b))
            .collect();
        sort_bookmarks(&mut v);
        Ok(v)
    }

    fn get_bookmark(&self, id: i64) -> Result<Option<Bookmark>> {
        self.ensure_loaded()?;
        let c = self.cache.borrow();
        Ok(c.bookmarks
            .iter()
            .find(|b| b.id == id)
            .map(|b| Self::to_bookmark(&c, b)))
    }

    fn search(&self, query: &str) -> Result<Vec<Bookmark>> {
        self.ensure_loaded()?;
        let results = self.client.search(query)?;
        let c = self.cache.borrow();
        Ok(results.iter().map(|b| Self::to_bookmark(&c, b)).collect())
    }

    fn upsert_bookmark(
        &self,
        folder_id: Option<i64>,
        url: &str,
        title: &str,
        description: &str,
    ) -> Result<(i64, bool)> {
        self.ensure_loaded()?;
        // Sanitize before anything reaches the shared server.
        let url = crate::sanitize::sanitize(url).map_err(|e| anyhow!("unsafe url: {e}"))?;
        let url = url.as_str();
        let folder_path = self.path_for(folder_id)?;

        if let Some(mut b) = self.client.find_by_url(url)? {
            // Fill in metadata only when provided (never clobber with blanks).
            if !title.trim().is_empty() || !description.trim().is_empty() {
                let t = if title.trim().is_empty() {
                    b.best_title()
                } else {
                    title.to_string()
                };
                let d = if description.trim().is_empty() {
                    b.best_description()
                } else {
                    description.to_string()
                };
                self.client.set_meta(b.id, &t, &d)?;
                b.title = t;
                b.description = d;
            }
            // Only (re)assign a folder when one was requested.
            if let Some(fp) = &folder_path {
                let mut tags = partition_tags(&b.tag_names).1;
                if let Some(tag) = encode_folder(fp) {
                    tags.push(tag);
                }
                self.client.set_tags(b.id, tags.clone())?;
                b.tag_names = tags;
            }
            let id = b.id;
            self.merge_cache(b);
            Ok((id, false))
        } else {
            let mut tags = Vec::new();
            if let Some(fp) = &folder_path {
                if let Some(tag) = encode_folder(fp) {
                    tags.push(tag);
                }
            }
            let created = self.client.create(url, title, description, &tags)?;
            let id = created.id;
            self.merge_cache(created);
            Ok((id, true))
        }
    }

    fn update_meta(&self, id: i64, title: &str, description: &str) -> Result<()> {
        self.client.set_meta(id, title, description)?;
        if let Some(b) = self
            .cache
            .borrow_mut()
            .bookmarks
            .iter_mut()
            .find(|b| b.id == id)
        {
            b.title = title.to_string();
            b.description = description.to_string();
        }
        Ok(())
    }

    fn set_image(&self, id: i64, image_path: Option<&str>) -> Result<()> {
        let mut c = self.cache.borrow_mut();
        match image_path {
            Some(p) => {
                c.images.insert(id, p.to_string());
            }
            None => {
                c.images.remove(&id);
            }
        }
        Ok(())
    }

    fn set_folder(&self, id: i64, folder_id: Option<i64>) -> Result<()> {
        self.ensure_loaded()?;
        let path = self.path_for(folder_id)?;
        self.retag_folder(id, path.as_deref())?;
        Self::rebuild_folders(&mut self.cache.borrow_mut());
        Ok(())
    }

    fn preview_url(&self, id: i64) -> Result<Option<String>> {
        self.ensure_loaded()?;
        let c = self.cache.borrow();
        let url = c.bookmarks.iter().find(|b| b.id == id).and_then(|b| {
            b.preview_image_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| self.client.absolute_url(s))
        });
        Ok(url)
    }

    fn delete_bookmark(&self, id: i64) -> Result<()> {
        self.client.delete(id)?;
        let mut c = self.cache.borrow_mut();
        c.bookmarks.retain(|b| b.id != id);
        c.images.remove(&id);
        Self::rebuild_folders(&mut c);
        Ok(())
    }

    fn set_tags(&self, id: i64, tags: &[String]) -> Result<()> {
        self.ensure_loaded()?;
        // Preserve the existing folder tag; replace user tags.
        let folder_tag = {
            let c = self.cache.borrow();
            let b = c
                .bookmarks
                .iter()
                .find(|b| b.id == id)
                .ok_or_else(|| anyhow!("unknown bookmark id {id}"))?;
            folder_path_of(b).and_then(|p| encode_folder(&p))
        };
        let mut new_tags: Vec<String> = Vec::new();
        let mut seen = BTreeSet::new();
        for t in tags {
            let n = normalize_tag(t);
            // Never let a user tag masquerade as a reserved folder tag.
            if n.is_empty() || is_folder_tag(&n) {
                continue;
            }
            if seen.insert(n.clone()) {
                new_tags.push(n);
            }
        }
        if let Some(ft) = folder_tag {
            new_tags.push(ft);
        }
        self.client.set_tags(id, new_tags.clone())?;
        if let Some(b) = self
            .cache
            .borrow_mut()
            .bookmarks
            .iter_mut()
            .find(|b| b.id == id)
        {
            b.tag_names = new_tags;
        }
        Ok(())
    }

    fn add_tags(&self, id: i64, tags: &[String]) -> Result<()> {
        self.ensure_loaded()?;
        let mut current = {
            let c = self.cache.borrow();
            let b = c
                .bookmarks
                .iter()
                .find(|b| b.id == id)
                .ok_or_else(|| anyhow!("unknown bookmark id {id}"))?;
            partition_tags(&b.tag_names).1
        };
        current.extend(tags.iter().cloned());
        self.set_tags(id, &current)
    }

    fn all_tags(&self) -> Result<Vec<(String, i64)>> {
        self.ensure_loaded()?;
        let c = self.cache.borrow();
        let mut counts: BTreeMap<String, i64> = BTreeMap::new();
        for b in &c.bookmarks {
            for t in partition_tags(&b.tag_names).1 {
                *counts.entry(t).or_default() += 1;
            }
        }
        Ok(counts.into_iter().collect())
    }

    fn rename_tag(&self, old: &str, new: &str) -> Result<()> {
        self.ensure_loaded()?;
        let old = normalize_tag(old);
        let new = normalize_tag(new);
        if new.is_empty() || is_folder_tag(&new) {
            anyhow::bail!("invalid tag name");
        }
        // Compute the new tag set for every affected bookmark first, so the
        // cache borrow is released before we start hitting the network.
        let updates: Vec<(i64, Vec<String>)> = {
            let c = self.cache.borrow();
            c.bookmarks
                .iter()
                .filter_map(|b| {
                    let (folder, user) = partition_tags(&b.tag_names);
                    if !user.iter().any(|t| normalize_tag(t) == old) {
                        return None;
                    }
                    let mut seen = BTreeSet::new();
                    let mut tags = Vec::new();
                    for t in user {
                        // Renaming onto an existing tag merges the two.
                        let n = if normalize_tag(&t) == old {
                            new.clone()
                        } else {
                            t
                        };
                        if seen.insert(n.clone()) {
                            tags.push(n);
                        }
                    }
                    if let Some(ft) = folder.and_then(|p| encode_folder(&p)) {
                        tags.push(ft);
                    }
                    Some((b.id, tags))
                })
                .collect()
        };
        for (id, tags) in updates {
            self.client.set_tags(id, tags.clone())?;
            if let Some(b) = self
                .cache
                .borrow_mut()
                .bookmarks
                .iter_mut()
                .find(|b| b.id == id)
            {
                b.tag_names = tags;
            }
        }
        Ok(())
    }

    fn refresh(&self) -> Result<()> {
        // Drop the cached snapshot so the next read re-fetches; preview images
        // are keyed by server id and stay valid.
        self.cache.borrow_mut().loaded = false;
        self.ensure_loaded()
    }

    fn trusted_image_host(&self) -> Option<String> {
        self.client.host()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(segs: &[&str]) -> Vec<String> {
        segs.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn encodes_folder_paths() {
        assert_eq!(encode_folder(&[]), None);
        assert_eq!(encode_folder(&p(&["music"])).unwrap(), "folder.music");
        assert_eq!(
            encode_folder(&p(&["music", "rock"])).unwrap(),
            "folder.music.rock"
        );
    }

    #[test]
    fn slugs_names_for_linkding() {
        // spaces -> '-', uppercase -> lower, '.' -> '_'
        assert_eq!(encode_folder(&p(&["My Music"])).unwrap(), "folder.my-music");
        assert_eq!(encode_folder(&p(&["v1.0"])).unwrap(), "folder.v1_0");
    }

    #[test]
    fn decodes_only_folder_tags() {
        assert_eq!(
            decode_folder("folder.music.rock").unwrap(),
            p(&["music", "rock"])
        );
        assert_eq!(decode_folder("guitar"), None);
        assert_eq!(decode_folder("folder."), None); // empty remainder
    }

    #[test]
    fn round_trips() {
        let path = p(&["dev", "rust"]);
        let tag = encode_folder(&path).unwrap();
        assert_eq!(decode_folder(&tag).unwrap(), path);
    }

    #[test]
    fn partitions_folder_and_user_tags() {
        let tags = p(&["guitar", "folder.music.rock", "live"]);
        let (folder, user) = partition_tags(&tags);
        assert_eq!(folder.unwrap(), p(&["music", "rock"]));
        assert_eq!(user, p(&["guitar", "live"]));
    }

    #[test]
    fn keeps_deepest_folder_when_multiple() {
        let tags = p(&["folder.music", "folder.music.rock"]);
        let (folder, _) = partition_tags(&tags);
        assert_eq!(folder.unwrap(), p(&["music", "rock"]));
    }

    #[test]
    fn urlencodes_query() {
        assert_eq!(urlencode("a b&c"), "a%20b%26c");
        assert_eq!(urlencode("plain.tilde~"), "plain.tilde~");
    }
}

#[cfg(test)]
mod server_tests {
    //! Integration tests against a tiny in-process HTTP server, so the REST
    //! client is exercised end-to-end (routing, auth header, pagination, JSON
    //! bodies) without needing a live linkding instance.
    use super::*;
    use crate::store::Store;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::thread;

    struct Req {
        method: String,
        path: String,
        auth: Option<String>,
        body: String,
    }

    /// Bind an ephemeral port and serve requests using `make(base)` as handler.
    /// Each response closes the connection, so one accept == one request.
    fn spawn<F, MK>(make: MK) -> (String, mpsc::Receiver<Req>)
    where
        MK: FnOnce(String) -> F,
        F: Fn(&Req) -> (u16, String) + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let handler = make(base.clone());
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut parts = line.split_whitespace();
                let method = parts.next().unwrap_or("").to_string();
                let path = parts.next().unwrap_or("").to_string();
                let mut auth = None;
                let mut len = 0usize;
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) == 0 {
                        break;
                    }
                    let t = h.trim_end();
                    if t.is_empty() {
                        break;
                    }
                    if let Some(idx) = t.find(':') {
                        let (k, v) = t.split_at(idx);
                        let v = v[1..].trim();
                        if k.eq_ignore_ascii_case("authorization") {
                            auth = Some(v.to_string());
                        } else if k.eq_ignore_ascii_case("content-length") {
                            len = v.parse().unwrap_or(0);
                        }
                    }
                }
                let mut body = vec![0u8; len];
                if len > 0 {
                    let _ = reader.read_exact(&mut body);
                }
                let req = Req {
                    method,
                    path,
                    auth,
                    body: String::from_utf8_lossy(&body).into_owned(),
                };
                let (status, rbody) = handler(&req);
                let _ = tx.send(req);
                let resp = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{rbody}",
                    rbody.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });
        (base, rx)
    }

    #[test]
    fn ping_sends_auth_and_returns_count() {
        let (base, rx) = spawn(|_| |_req| (200, r#"{"count":7,"next":null,"results":[]}"#.into()));
        let client = Linkding::new(&base, "secret-token").unwrap();
        assert_eq!(client.ping().unwrap(), 7);
        let req = rx.recv().unwrap();
        assert_eq!(req.method, "GET");
        assert!(req.path.starts_with("/api/bookmarks/"));
        assert_eq!(req.auth.as_deref(), Some("Token secret-token"));
    }

    #[test]
    fn list_all_follows_pagination() {
        let (base, _rx) = spawn(|base| {
            move |req: &Req| {
                if req.path.contains("offset=100") {
                    (200, r#"{"count":2,"next":null,"results":[{"id":2,"url":"https://b.com/","tag_names":[]}]}"#.into())
                } else {
                    (
                        200,
                        format!(
                            r#"{{"count":2,"next":"{base}/api/bookmarks/?limit=100&offset=100","results":[{{"id":1,"url":"https://a.com/","tag_names":[]}}]}}"#
                        ),
                    )
                }
            }
        });
        let client = Linkding::new(&base, "t").unwrap();
        let all = client.list_all().unwrap();
        assert_eq!(all.iter().map(|b| b.id).collect::<Vec<_>>(), vec![1, 2]);
    }

    #[test]
    fn create_posts_body_and_parses_response() {
        let (base, rx) = spawn(|_| {
            |_req| {
                (
                    201,
                    r#"{"id":42,"url":"https://x.com/","title":"X","tag_names":["folder.dev"]}"#
                        .into(),
                )
            }
        });
        let client = Linkding::new(&base, "t").unwrap();
        let bm = client
            .create("https://x.com/", "X", "", &["folder.dev".into()])
            .unwrap();
        assert_eq!(bm.id, 42);
        let req = rx.recv().unwrap();
        assert_eq!(req.method, "POST");
        assert!(req.body.contains("https://x.com/"));
        assert!(req.body.contains("folder.dev"));
    }

    #[test]
    fn find_by_url_reads_check_endpoint() {
        let (base, _rx) = spawn(|_| {
            |_req| {
                (
                    200,
                    r#"{"bookmark":{"id":5,"url":"https://y.com/","tag_names":[]}}"#.into(),
                )
            }
        });
        let client = Linkding::new(&base, "t").unwrap();
        assert_eq!(client.find_by_url("https://y.com/").unwrap().unwrap().id, 5);
    }

    #[test]
    fn find_by_url_none_when_absent() {
        let (base, _rx) = spawn(|_| |_req| (200, r#"{"bookmark":null}"#.into()));
        let client = Linkding::new(&base, "t").unwrap();
        assert!(client
            .find_by_url("https://missing.com/")
            .unwrap()
            .is_none());
    }

    #[test]
    fn delete_hits_correct_path() {
        let (base, rx) = spawn(|_| |_req| (204, String::new()));
        let client = Linkding::new(&base, "t").unwrap();
        client.delete(9).unwrap();
        let req = rx.recv().unwrap();
        assert_eq!(req.method, "DELETE");
        assert!(req.path.ends_with("/api/bookmarks/9/"));
    }

    #[test]
    fn store_derives_folder_tree_and_hides_folder_tags() {
        let (base, _rx) = spawn(|_| {
            |_req| {
                (
                    200,
                    r#"{"count":2,"next":null,"results":[
                       {"id":1,"url":"https://a.com/","title":"A","tag_names":["folder.dev.rust","lang"]},
                       {"id":2,"url":"https://b.com/","title":"B","tag_names":[]}
                    ]}"#
                    .into(),
                )
            }
        });
        let store = LinkdingStore::new(&base, "t").unwrap();
        // Folder tree derived from the "dev.rust" tag: dev, then dev/rust.
        let tree = store.folder_tree().unwrap();
        assert_eq!(tree.len(), 2);
        assert_eq!(tree[0].folder.name, "dev");
        assert_eq!(tree[1].folder.name, "rust");
        assert_eq!(tree[1].depth, 1);
        // The folder tag is hidden from the bookmark's user tags.
        let all = store.all_bookmarks().unwrap();
        let a = all.iter().find(|b| b.url.contains("a.com")).unwrap();
        assert_eq!(a.tags, vec!["lang".to_string()]);
    }
}

#[cfg(test)]
mod rename_folder_tests {
    use super::*;
    use crate::store::Store;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::thread;

    /// Mock server: GET list returns one bookmark in folder.dev; everything
    /// else (PATCH/POST) succeeds.
    fn spawn_stub() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut len = 0usize;
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) == 0 {
                        break;
                    }
                    let t = h.trim_end();
                    if t.is_empty() {
                        break;
                    }
                    if let Some(i) = t.find(':') {
                        let (k, v) = t.split_at(i);
                        if k.eq_ignore_ascii_case("content-length") {
                            len = v[1..].trim().parse().unwrap_or(0);
                        }
                    }
                }
                if len > 0 {
                    let mut b = vec![0u8; len];
                    let _ = reader.read_exact(&mut b);
                }
                let body = if line.starts_with("GET") {
                    r#"{"count":1,"next":null,"results":[
                       {"id":1,"url":"https://a.com/","title":"A","tag_names":["folder.dev"]}]}"#
                } else {
                    "{}"
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        base
    }

    #[test]
    fn rename_folder_with_bookmarks_works() {
        let store = LinkdingStore::new(&spawn_stub(), "t").unwrap();
        let id = store.folder_tree().unwrap()[0].folder.id;
        store.rename_folder(id, "development").unwrap();
        let tree = store.folder_tree().unwrap();
        assert_eq!(tree.len(), 1);
        assert_eq!(tree[0].folder.name, "development");
    }

    #[test]
    fn renaming_empty_folder_does_not_delete_it() {
        let store = LinkdingStore::new(&spawn_stub(), "t").unwrap();
        let id = store.create_folder(None, "notes").unwrap();
        assert!(
            store
                .folder_tree()
                .unwrap()
                .iter()
                .any(|n| n.folder.id == id),
            "empty folder should be listed after creation"
        );
        store.rename_folder(id, "journal").unwrap();
        let tree = store.folder_tree().unwrap();
        assert!(
            tree.iter().any(|n| n.folder.name == "journal"),
            "renamed empty folder vanished! tree = {:?}",
            tree.iter().map(|n| &n.folder.name).collect::<Vec<_>>()
        );
    }

    #[test]
    fn empty_folder_survives_other_mutations() {
        let store = LinkdingStore::new(&spawn_stub(), "t").unwrap();
        store.create_folder(None, "notes").unwrap();
        // Any unrelated mutation triggers a folder-registry rebuild.
        store.set_tags(1, &["x".into()]).unwrap();
        let tree = store.folder_tree().unwrap();
        assert!(
            tree.iter().any(|n| n.folder.name == "notes"),
            "empty folder vanished after an unrelated mutation"
        );
    }
}
