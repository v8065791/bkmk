//! URL sanitization.
//!
//! Security posture: we only ever store and open `http(s)` URLs. Anything else
//! (`javascript:`, `data:`, `file:`, `chrome:` ...) is rejected outright so a
//! malicious bookmarks export can never make us open a dangerous scheme.
//!
//! On top of that we normalize the URL and strip common tracking parameters so
//! the stored form is stable and privacy-preserving.

use thiserror::Error;
use url::Url;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum SanitizeError {
    #[error("empty url")]
    Empty,
    #[error("could not parse url: {0}")]
    Parse(String),
    #[error("unsupported scheme `{0}` (only http/https are allowed)")]
    Scheme(String),
    #[error("url has no host")]
    NoHost,
}

/// Query-parameter names (exact match, case-insensitive) that are pure tracking
/// noise and safe to drop.
const TRACKING_EXACT: &[&str] = &[
    "fbclid",
    "gclid",
    "dclid",
    "gbraid",
    "wbraid",
    "msclkid",
    "yclid",
    "mc_eid",
    "mc_cid",
    "igshid",
    "vero_id",
    "oly_anon_id",
    "oly_enc_id",
    "_openstat",
    "wickedid",
    "twclid",
    "ttclid",
];

/// Query-parameter name prefixes that are tracking noise (e.g. `utm_source`).
const TRACKING_PREFIXES: &[&str] = &["utm_", "pk_", "mtm_", "matomo_", "hsa_", "spm_"];

fn is_tracking_param(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    TRACKING_EXACT.contains(&k.as_str()) || TRACKING_PREFIXES.iter().any(|p| k.starts_with(p))
}

/// Sanitize and normalize a raw URL string.
///
/// Returns the cleaned canonical URL, or an error if it is unusable / unsafe.
pub fn sanitize(raw: &str) -> Result<String, SanitizeError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(SanitizeError::Empty);
    }

    let mut url = Url::parse(trimmed).map_err(|e| SanitizeError::Parse(e.to_string()))?;

    match url.scheme() {
        "http" | "https" => {}
        other => return Err(SanitizeError::Scheme(other.to_string())),
    }

    if url.host_str().is_none() {
        return Err(SanitizeError::NoHost);
    }

    // Never persist embedded credentials (`https://user:pass@host`).
    let _ = url.set_username("");
    let _ = url.set_password(None);

    // Drop tracking query parameters. Rebuild the query from the survivors.
    let survivors: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(k, _)| !is_tracking_param(k))
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    if url.query().is_some() {
        if survivors.is_empty() {
            url.set_query(None);
        } else {
            let mut qs = url.query_pairs_mut();
            qs.clear();
            for (k, v) in &survivors {
                qs.append_pair(k, v);
            }
            drop(qs);
        }
    }

    // Drop a trailing empty fragment ("#") but keep meaningful anchors.
    if url.fragment() == Some("") {
        url.set_fragment(None);
    }

    Ok(url.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_dangerous_schemes() {
        assert!(matches!(
            sanitize("javascript:alert(1)"),
            Err(SanitizeError::Scheme(_))
        ));
        assert!(matches!(
            sanitize("file:///etc/passwd"),
            Err(SanitizeError::Scheme(_))
        ));
        assert!(matches!(
            sanitize("data:text/html,<h1>x"),
            Err(SanitizeError::Scheme(_))
        ));
    }

    #[test]
    fn strips_tracking_params() {
        let out = sanitize("https://example.com/p?utm_source=x&id=7&fbclid=abc").unwrap();
        assert_eq!(out, "https://example.com/p?id=7");
    }

    #[test]
    fn drops_all_query_when_only_tracking() {
        let out = sanitize("https://example.com/?utm_medium=email").unwrap();
        assert_eq!(out, "https://example.com/");
    }

    #[test]
    fn strips_credentials() {
        let out = sanitize("https://user:secret@example.com/x").unwrap();
        assert_eq!(out, "https://example.com/x");
    }

    #[test]
    fn keeps_meaningful_fragment() {
        let out = sanitize("https://example.com/docs#section").unwrap();
        assert_eq!(out, "https://example.com/docs#section");
    }
}
