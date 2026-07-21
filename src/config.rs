//! Filesystem locations and persisted settings.
//!
//! Everything lives under a single data directory so the tool stays portable
//! and trivially backed up:
//!
//! ```text
//! $XDG_DATA_HOME/bkmk/        (or ~/.local/share/bkmk on Linux)
//!   bkmk.db                   sqlite database
//!   images/<sha>.<ext>        cached preview images
//!   config                    key=value settings (chmod 0600; holds the token)
//! ```

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// Which storage backend to use, resolved from settings + environment.
pub enum Backend {
    /// Embedded single-file sqlite database (default).
    Sqlite,
    /// Remote linkding server shared with the browser extension / mobile.
    Linkding { url: String, token: String },
}

/// Persisted user settings (the `config` file). Written by the in-app settings
/// menu so the linkding URL/token survive across runs without exporting env
/// vars each time. A plain `key=value` file — deliberately not TOML/JSON to
/// avoid a parser dependency.
#[derive(Debug, Default, Clone)]
pub struct Settings {
    pub backend: Option<String>,
    pub linkding_url: Option<String>,
    pub linkding_token: Option<String>,
}

fn settings_path() -> Result<PathBuf> {
    Ok(data_dir()?.join("config"))
}

/// Load settings from disk; a missing/unreadable file yields defaults.
pub fn load_settings() -> Settings {
    let mut s = Settings::default();
    let Ok(path) = settings_path() else {
        return s;
    };
    let Ok(text) = fs::read_to_string(&path) else {
        return s;
    };
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim().to_string();
        match key.trim() {
            "backend" => s.backend = Some(value),
            "linkding_url" => s.linkding_url = Some(value),
            "linkding_token" => s.linkding_token = Some(value),
            _ => {}
        }
    }
    s
}

/// Persist settings, creating the file `0600` (owner-only) since it holds the
/// API token.
pub fn save_settings(s: &Settings) -> Result<()> {
    let dir = data_dir()?;
    ensure_dir(&dir)?;
    let path = dir.join("config");
    let mut out = String::from("# bkmk settings — keep private (contains API token)\n");
    if let Some(b) = &s.backend {
        out.push_str(&format!("backend={b}\n"));
    }
    if let Some(u) = &s.linkding_url {
        out.push_str(&format!("linkding_url={u}\n"));
    }
    if let Some(t) = &s.linkding_token {
        out.push_str(&format!("linkding_token={t}\n"));
    }
    fs::write(&path, out).with_context(|| format!("writing {}", path.display()))?;
    restrict_perms(&path);
    Ok(())
}

/// Best-effort `chmod 0600` so the token is not world/group readable.
fn restrict_perms(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// Resolve the active backend. Precedence: environment variables override the
/// saved settings file, which overrides the default (sqlite). The linkding
/// backend needs a URL and token from either source.
pub fn backend() -> Result<Backend> {
    let file = load_settings();
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());

    let selected = env("BKMK_BACKEND")
        .or(file.backend.clone())
        .unwrap_or_else(|| "sqlite".into());

    match selected.as_str() {
        "sqlite" => Ok(Backend::Sqlite),
        "linkding" => {
            let url = env("BKMK_LINKDING_URL").or(file.linkding_url).context(
                "linkding URL not set (use the in-app settings menu or BKMK_LINKDING_URL)",
            )?;
            let token = env("BKMK_LINKDING_TOKEN").or(file.linkding_token).context(
                "linkding token not set (use the in-app settings menu or BKMK_LINKDING_TOKEN)",
            )?;
            Ok(Backend::Linkding { url, token })
        }
        other => anyhow::bail!("unknown backend `{other}` (expected `sqlite` or `linkding`)"),
    }
}

/// Root data directory, honouring `$BKMK_DATA_DIR` for tests / power users.
pub fn data_dir() -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os("BKMK_DATA_DIR") {
        return Ok(PathBuf::from(dir));
    }
    let base =
        dirs::data_dir().context("could not determine a data directory for this platform")?;
    Ok(base.join("bkmk"))
}

/// Path to the sqlite database, creating the parent directory if needed.
pub fn db_path() -> Result<PathBuf> {
    let dir = data_dir()?;
    ensure_dir(&dir)?;
    Ok(dir.join("bkmk.db"))
}

/// Directory holding cached preview images.
pub fn image_dir() -> Result<PathBuf> {
    let dir = data_dir()?.join("images");
    ensure_dir(&dir)?;
    Ok(dir)
}

fn ensure_dir(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir).with_context(|| format!("could not create directory {}", dir.display()))
}
