//! Fetch a page and extract lightweight metadata + a preview image.
//!
//! Everything here is defensive against hostile pages:
//! - hard timeouts and a bounded redirect count,
//! - response bodies are size-capped (HTML and images) to avoid memory blow-ups,
//! - downloaded image bytes are *decoded* before being cached, so we never
//!   persist arbitrary data masquerading as an image,
//! - obvious loopback / link-local hosts are refused as a cheap SSRF guard.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::io::Cursor;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use scraper::{Html, Selector};
use url::Url;

const USER_AGENT: &str = concat!("bkmk/", env!("CARGO_PKG_VERSION"), " (+bookmark manager)");
const MAX_HTML_BYTES: u64 = 4 * 1024 * 1024; // 4 MiB
const MAX_IMAGE_BYTES: u64 = 8 * 1024 * 1024; // 8 MiB
const TIMEOUT: Duration = Duration::from_secs(15);
const MAX_REDIRECTS: u32 = 5;
/// Cached previews are downscaled so this dimension is the upper bound.
const MAX_IMAGE_DIM: u32 = 800;

/// Metadata scraped from a page.
#[derive(Debug, Default, Clone)]
pub struct Scraped {
    pub title: String,
    pub description: String,
    /// Absolute URL of a preview image, if one was advertised.
    pub image_url: Option<String>,
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .user_agent(USER_AGENT)
        .timeout_global(Some(TIMEOUT))
        .max_redirects(0)
        .http_status_as_error(false)
        .build()
        .into()
}

/// Reject the most obvious internal targets. Not a complete SSRF defense (it
/// does not resolve DNS), but it blocks trivially dangerous literals.
fn is_local_host(url: &Url) -> bool {
    match url.host_str() {
        None => true,
        Some(host) => {
            let h = host.to_ascii_lowercase();
            h == "localhost"
                || h.ends_with(".localhost")
                || h == "127.0.0.1"
                || h.starts_with("127.")
                || h == "0.0.0.0"
                || h == "::1"
                || h.starts_with("10.")
                || h.starts_with("192.168.")
                || h.starts_with("169.254.")
                || (h.starts_with("172.")
                    && h.split('.')
                        .nth(1)
                        .and_then(|o| o.parse::<u8>().ok())
                        .map(|o| (16..=31).contains(&o))
                        .unwrap_or(false))
        }
    }
}

/// Fetch `url` and extract title / description / preview-image URL.
pub fn fetch_metadata(url: &str) -> Result<Scraped> {
    let (bytes, final_url) = fetch_bounded(url, MAX_HTML_BYTES, None, "page")?;
    let body = String::from_utf8(bytes).context("page body is not UTF-8")?;
    Ok(parse_metadata(&body, &final_url))
}

/// Parse metadata out of an HTML document. Split out for testability.
pub fn parse_metadata(html: &str, base: &Url) -> Scraped {
    let doc = Html::parse_document(html);

    let title = meta_property(&doc, "og:title")
        .or_else(|| first_text(&doc, "title"))
        .unwrap_or_default()
        .trim()
        .to_string();

    let description = meta_property(&doc, "og:description")
        .or_else(|| meta_name(&doc, "description"))
        .unwrap_or_default()
        .trim()
        .to_string();

    let img = meta_property(&doc, "og:image")
        .or_else(|| meta_property(&doc, "og:image:url"))
        .or_else(|| meta_name(&doc, "twitter:image"))
        .or_else(|| attr_of(&doc, "link[rel='image_src']", "href"));

    // Resolve relative image URLs and keep only safe http(s) ones.
    let image_url = img
        .and_then(|raw| base.join(raw.trim()).ok())
        .and_then(|u| matches!(u.scheme(), "http" | "https").then(|| u.to_string()));

    Scraped {
        title,
        description,
        image_url,
    }
}

/// Download an image and cache it (downscaled, re-encoded as PNG). Returns the
/// cache filename to store in the database. Untrusted URLs (e.g. a page's
/// `og:image`) are refused if they target an internal host.
pub fn cache_image(image_url: &str, dest_dir: &std::path::Path) -> Result<String> {
    cache_image_inner(image_url, dest_dir, None)
}

/// Like [`cache_image`], but relaxes the internal-host guard for exactly one
/// trusted host — the user's own configured server, which usually lives on a
/// LAN or localhost. Any other host (e.g. an external preview URL stored by
/// another client) still goes through the full guard.
pub fn cache_image_scoped(
    image_url: &str,
    dest_dir: &std::path::Path,
    trusted_host: Option<&str>,
) -> Result<String> {
    cache_image_inner(image_url, dest_dir, trusted_host)
}

fn cache_image_inner(
    image_url: &str,
    dest_dir: &std::path::Path,
    trusted_host: Option<&str>,
) -> Result<String> {
    let (bytes, _) = fetch_bounded(image_url, MAX_IMAGE_BYTES, trusted_host, "image")?;

    // Decode to validate + downscale; never persist unvalidated bytes.
    let img = image::load_from_memory(&bytes).context("decoding image")?;
    let img = img.thumbnail(MAX_IMAGE_DIM, MAX_IMAGE_DIM);

    let filename = format!("{}.png", hash_str(image_url));
    let path: PathBuf = dest_dir.join(&filename);
    let mut buf = Cursor::new(Vec::new());
    img.write_to(&mut buf, image::ImageFormat::Png)
        .context("encoding cached image")?;
    std::fs::write(&path, buf.into_inner())
        .with_context(|| format!("writing {}", path.display()))?;

    Ok(filename)
}

/// Follow redirects ourselves so every hop is subjected to the SSRF policy.
fn fetch_bounded(
    raw_url: &str,
    limit: u64,
    trusted_host: Option<&str>,
    kind: &str,
) -> Result<(Vec<u8>, Url)> {
    let client = agent();
    let mut url = Url::parse(raw_url).context("invalid url")?;
    for redirects in 0..=MAX_REDIRECTS {
        if !matches!(url.scheme(), "http" | "https") {
            bail!("refusing non-http(s) {kind} URL");
        }
        let trusted = matches!((trusted_host, url.host_str()), (Some(a), Some(h)) if h.eq_ignore_ascii_case(a));
        if !trusted && is_local_host(&url) {
            bail!("refusing to fetch {kind} from a local/internal host");
        }
        let mut resp = client
            .get(url.as_str())
            .call()
            .with_context(|| format!("requesting {url}"))?;
        if resp.status().is_redirection() {
            if redirects == MAX_REDIRECTS {
                bail!("too many redirects while requesting {kind}");
            }
            let location = resp
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .context("redirect response omitted Location")?;
            url = url.join(location).context("invalid redirect URL")?;
            continue;
        }
        if !resp.status().is_success() {
            bail!("requesting {kind} returned HTTP {}", resp.status());
        }
        let bytes = resp
            .body_mut()
            .with_config()
            .limit(limit)
            .read_to_vec()
            .with_context(|| format!("reading {kind} response body"))?;
        return Ok((bytes, url));
    }
    unreachable!()
}

fn hash_str(s: &str) -> String {
    let mut h = DefaultHasher::new();
    s.hash(&mut h);
    format!("{:016x}", h.finish())
}

// ---- small scraper helpers ---------------------------------------------

fn sel(s: &str) -> Selector {
    // Every caller passes a string literal, all of which are valid CSS, so this
    // parse is infallible by construction.
    #[allow(clippy::expect_used)]
    Selector::parse(s).expect("static selector")
}

fn first_text(doc: &Html, css: &str) -> Option<String> {
    doc.select(&sel(css))
        .next()
        .map(|e| e.text().collect::<String>())
}

fn attr_of(doc: &Html, css: &str, attr: &str) -> Option<String> {
    doc.select(&sel(css))
        .next()
        .and_then(|e| e.value().attr(attr))
        .map(|s| s.to_string())
}

fn meta_name(doc: &Html, name: &str) -> Option<String> {
    attr_of(doc, &format!("meta[name=\"{name}\"]"), "content")
}

fn meta_property(doc: &Html, property: &str) -> Option<String> {
    attr_of(doc, &format!("meta[property=\"{property}\"]"), "content")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_og_metadata() {
        let html = r#"
            <html><head>
              <title>Fallback Title</title>
              <meta name="description" content="fallback desc">
              <meta property="og:title" content="OG Title">
              <meta property="og:image" content="/img/cover.png">
            </head><body></body></html>
        "#;
        let base = Url::parse("https://example.com/page").unwrap();
        let m = parse_metadata(html, &base);
        assert_eq!(m.title, "OG Title");
        assert_eq!(m.description, "fallback desc");
        assert_eq!(
            m.image_url.as_deref(),
            Some("https://example.com/img/cover.png")
        );
    }

    #[test]
    fn blocks_local_hosts() {
        assert!(is_local_host(&Url::parse("http://localhost/x").unwrap()));
        assert!(is_local_host(&Url::parse("http://127.0.0.1/x").unwrap()));
        assert!(is_local_host(&Url::parse("http://192.168.1.5/x").unwrap()));
        assert!(is_local_host(&Url::parse("http://172.16.0.1/x").unwrap()));
        assert!(!is_local_host(
            &Url::parse("https://example.com/x").unwrap()
        ));
        assert!(!is_local_host(&Url::parse("http://172.32.0.1/x").unwrap()));
    }
}
