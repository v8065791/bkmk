//! bkmk — a keyboard-driven TUI bookmark manager.
//!
//! Running with no subcommand launches the TUI. Subcommands provide scriptable
//! import / add / scrape operations over the same database.

mod config;
mod db;
mod export;
mod import;
mod linkding;
mod model;
mod sanitize;
mod scrape;
mod store;
mod tui;

use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

use store::Store;

#[derive(Parser)]
#[command(name = "bkmk", version, about = "Keyboard-driven TUI bookmark manager")]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Launch the interactive TUI (this is the default).
    Tui,
    /// Import bookmarks from a browser export (Netscape HTML or Chrome/Firefox JSON).
    Import {
        /// Path to the exported bookmarks file.
        file: PathBuf,
        /// Parse and report, but do not write to the database.
        #[arg(long)]
        dry_run: bool,
    },
    /// Add a single bookmark, scraping its title/description/preview image.
    Add {
        /// The URL to bookmark.
        url: String,
        /// Attach a tag (may be repeated).
        #[arg(short, long = "tag")]
        tags: Vec<String>,
        /// Skip network scraping.
        #[arg(long)]
        no_scrape: bool,
    },
    /// Scrape metadata + preview images for stored bookmarks.
    Scrape {
        /// Re-scrape everything, not just bookmarks missing data.
        #[arg(long)]
        all: bool,
    },
    /// Print all bookmarks as plain text.
    List,
    /// Export everything to a file (folders + tags preserved).
    Export {
        /// Output path; `.json` → Firefox JSON, otherwise Netscape HTML.
        file: PathBuf,
    },
    /// Check the configured backend (connectivity, auth, counts).
    Doctor,
    /// View or change persisted settings (backend, linkding URL/token).
    Config {
        /// Print the current settings instead of changing them.
        #[arg(long)]
        show: bool,
        /// Backend to use: `sqlite` or `linkding`.
        #[arg(long)]
        backend: Option<String>,
        /// linkding server URL.
        #[arg(long)]
        url: Option<String>,
        /// linkding API token (stored in a 0600 file).
        #[arg(long)]
        token: Option<String>,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        None | Some(Command::Tui) => tui::run(),
        Some(Command::Import { file, dry_run }) => cmd_import(&file, dry_run),
        Some(Command::Add {
            url,
            tags,
            no_scrape,
        }) => cmd_add(&url, &tags, no_scrape),
        Some(Command::Scrape { all }) => cmd_scrape(all),
        Some(Command::List) => cmd_list(),
        Some(Command::Export { file }) => cmd_export(&file),
        Some(Command::Doctor) => cmd_doctor(),
        Some(Command::Config {
            show,
            backend,
            url,
            token,
        }) => cmd_config(show, backend, url, token),
    }
}

/// View or update the persisted settings file.
fn cmd_config(
    show: bool,
    backend: Option<String>,
    url: Option<String>,
    token: Option<String>,
) -> Result<()> {
    let mut settings = config::load_settings();

    if show || (backend.is_none() && url.is_none() && token.is_none()) {
        println!(
            "backend:        {}",
            settings.backend.as_deref().unwrap_or("sqlite (default)")
        );
        println!(
            "linkding_url:   {}",
            settings.linkding_url.as_deref().unwrap_or("(unset)")
        );
        println!(
            "linkding_token: {}",
            settings
                .linkding_token
                .as_deref()
                .map(mask_token)
                .unwrap_or_else(|| "(unset)".into())
        );
        return Ok(());
    }

    if let Some(b) = backend {
        if b != "sqlite" && b != "linkding" {
            anyhow::bail!("backend must be `sqlite` or `linkding`");
        }
        settings.backend = Some(b);
    }
    if let Some(u) = url {
        settings.linkding_url = Some(u);
    }
    if let Some(t) = token {
        settings.linkding_token = Some(t);
    }
    config::save_settings(&settings)?;
    println!("Settings saved. Run `bkmk doctor` to verify.");
    Ok(())
}

/// Open the configured storage backend. Defaults to the embedded sqlite
/// database; set `BKMK_BACKEND=linkding` (+ URL/token) to use a linkding server.
fn open_store() -> Result<Box<dyn Store>> {
    store::open()
}

fn cmd_import(file: &std::path::Path, dry_run: bool) -> Result<()> {
    let items = import::parse_file(file)?;
    println!("Parsed {} bookmark(s) from {}", items.len(), file.display());
    if dry_run {
        for it in &items {
            let path = it.folders.join("/");
            println!("  [{}] {}  {}", path, it.title, it.url);
        }
        return Ok(());
    }
    let store = open_store()?;
    let stats = import::apply(store.as_ref(), &items, |done, total| {
        // Progress line for large (esp. linkding) imports; overwrite in place.
        if done == total || done % 25 == 0 {
            eprint!("\r  importing {done}/{total}…");
        }
    })?;
    eprintln!("\r{:40}", ""); // clear the progress line
    println!(
        "Imported: {} added, {} updated, {} skipped (unsafe/invalid), {} failed.",
        stats.added, stats.updated, stats.skipped, stats.failed
    );
    Ok(())
}

fn cmd_export(file: &std::path::Path) -> Result<()> {
    let store = open_store()?;
    let count = export::to_file(store.as_ref(), file)?;
    println!("Exported {count} bookmark(s) to {}", file.display());
    Ok(())
}

fn cmd_add(url: &str, tags: &[String], no_scrape: bool) -> Result<()> {
    let clean = sanitize::sanitize(url).context("url rejected")?;
    let store = open_store()?;

    let meta = if no_scrape {
        None
    } else {
        match scrape::fetch_metadata(&clean) {
            Ok(m) => Some(m),
            Err(e) => {
                eprintln!("warning: scrape failed: {e:#}");
                None
            }
        }
    };

    let (title, description) = meta
        .as_ref()
        .map(|m| (m.title.clone(), m.description.clone()))
        .unwrap_or_default();

    let (id, created) = store.upsert_bookmark(None, &clean, &title, &description)?;
    if !tags.is_empty() {
        store.add_tags(id, tags)?;
    }

    // Fetch a preview image if one was advertised.
    if let Some(img) = meta.and_then(|m| m.image_url) {
        let dir = config::image_dir()?;
        match scrape::cache_image(&img, &dir) {
            Ok(name) => store.set_image(id, Some(&name))?,
            Err(e) => eprintln!("warning: image fetch failed: {e:#}"),
        }
    }

    println!("{} {}", if created { "Added" } else { "Updated" }, clean);
    Ok(())
}

fn cmd_scrape(all: bool) -> Result<()> {
    let store = open_store()?;
    let dir = config::image_dir()?;
    let bookmarks = store.all_bookmarks()?;
    let mut done = 0;
    for b in &bookmarks {
        let needs = all || b.title.trim().is_empty() || b.image_path.is_none();
        if !needs {
            continue;
        }
        match scrape::fetch_metadata(&b.url) {
            Ok(meta) => {
                let title = if meta.title.is_empty() {
                    b.title.clone()
                } else {
                    meta.title
                };
                store.update_meta(b.id, &title, &meta.description)?;
                if let Some(img) = meta.image_url {
                    if let Ok(name) = scrape::cache_image(&img, &dir) {
                        store.set_image(b.id, Some(&name))?;
                    }
                }
                done += 1;
                println!("scraped: {}", b.url);
            }
            Err(e) => eprintln!("skip {}: {e:#}", b.url),
        }
    }
    println!("Scraped {done} bookmark(s).");
    Ok(())
}

/// Diagnose the configured backend: verify it is reachable and report counts.
/// Exits non-zero on failure so it is usable in scripts / health checks.
fn cmd_doctor() -> Result<()> {
    match config::backend()? {
        config::Backend::Sqlite => {
            let path = config::db_path()?;
            println!("Backend:   sqlite (embedded, standalone)");
            println!("Database:  {}", path.display());
            let db = db::Db::open(&path)?;
            let bookmarks = db.all_bookmarks()?.len();
            let folders = db.folder_tree()?.len();
            println!("Bookmarks: {bookmarks}");
            println!("Folders:   {folders}");
            println!("Status:    OK");
        }
        config::Backend::Linkding { url, token } => {
            println!("Backend:   linkding (shared with browser extension / mobile)");
            println!("URL:       {url}");
            println!("Token:     {}", mask_token(&token));
            let client = linkding::Linkding::new(&url, &token)?;
            match client.ping() {
                Ok(count) => println!("Status:    connected OK ({count} bookmarks on server)"),
                Err(e) => {
                    eprintln!("Status:    FAILED — {e:#}");
                    std::process::exit(1);
                }
            }
        }
    }
    Ok(())
}

/// Show only enough of a secret to recognise it, never the whole token.
fn mask_token(token: &str) -> String {
    let n = token.chars().count();
    if n <= 6 {
        return "•••".into();
    }
    let head: String = token.chars().take(3).collect();
    format!("{head}…({n} chars)")
}

fn cmd_list() -> Result<()> {
    let store = open_store()?;
    for b in store.all_bookmarks()? {
        let tags = if b.tags.is_empty() {
            String::new()
        } else {
            format!(" #{}", b.tags.join(" #"))
        };
        println!("{}\n    {}{}", b.label(), b.url, tags);
    }
    Ok(())
}
