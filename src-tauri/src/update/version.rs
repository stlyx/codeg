//! Release checking and version comparison.
//!
//! Both desktop and server modes check the fork's GitHub Releases API
//! (`stlyx/codeg`) so version checks work without signed `latest.json`
//! updater manifests. When the unauthenticated GitHub REST API is rate-limited
//! (403/429), the check falls back to resolving the 302 redirect target of
//! `https://github.com/stlyx/codeg/releases/latest`.

use std::sync::LazyLock;
use std::time::Duration;

use reqwest::header::{ACCEPT, LOCATION};
use reqwest::StatusCode;
use serde::Deserialize;

use crate::app_error::AppCommandError;

/// GitHub Releases API endpoint for the latest published fork release.
pub const UPDATE_RELEASE_API_URL: &str =
    "https://api.github.com/repos/stlyx/codeg/releases/latest";

/// GitHub latest-release page URL (used as a rate-limit-free redirect fallback
/// when the REST API returns 403/429).
pub const UPDATE_RELEASE_PAGE_URL: &str = "https://github.com/stlyx/codeg/releases/latest";

/// Update manifest URL — mirrors the `endpoints` entry in `tauri.conf.json`.
pub const UPDATE_MANIFEST_URL: &str =
    "https://github.com/stlyx/codeg/releases/latest/download/latest.json";

/// Deterministic base for "latest" release assets.
pub const RELEASE_DOWNLOAD_BASE: &str =
    "https://github.com/stlyx/codeg/releases/latest/download";

/// The release assets of one version, whatever the latest is by now.
pub fn release_base(version: &str) -> String {
    format!("https://github.com/stlyx/codeg/releases/download/v{version}")
}

/// Short-timeout client for the small release check. Proxy env vars are
/// sampled at build time, so `init_proxy_from_db` must run before the first
/// request — both startup paths already do that.
static MANIFEST_HTTP_CLIENT: LazyLock<Result<reqwest::Client, String>> = LazyLock::new(|| {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(8))
        .timeout(Duration::from_secs(15))
        .user_agent(concat!("codeg/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| format!("failed to initialize update manifest client: {e}"))
});

/// Client that stops at the first redirect so we can read the resolved tag
/// from `releases/latest`'s `Location` header without hitting GitHub API rate
/// limits.
static NO_REDIRECT_HTTP_CLIENT: LazyLock<Result<reqwest::Client, String>> = LazyLock::new(|| {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(8))
        .timeout(Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(concat!("codeg/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| format!("failed to initialize update redirect client: {e}"))
});

/// Long-lived client for asset downloads (tens of MB). No *overall* request
/// timeout — a slow-but-progressing download must not be killed mid-stream —
/// but a `read_timeout` bounds stalls: a connection that stops delivering
/// bytes is dropped instead of hanging forever and holding the update lock.
static DOWNLOAD_HTTP_CLIENT: LazyLock<Result<reqwest::Client, String>> = LazyLock::new(|| {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(8))
        .read_timeout(Duration::from_secs(120))
        .user_agent(concat!("codeg/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| format!("failed to initialize update download client: {e}"))
});

pub fn manifest_client() -> Result<&'static reqwest::Client, AppCommandError> {
    MANIFEST_HTTP_CLIENT.as_ref().map_err(|err| {
        AppCommandError::network("Failed to initialize update HTTP client").with_detail(err.clone())
    })
}

fn no_redirect_client() -> Result<&'static reqwest::Client, AppCommandError> {
    NO_REDIRECT_HTTP_CLIENT.as_ref().map_err(|err| {
        AppCommandError::network("Failed to initialize update redirect client")
            .with_detail(err.clone())
    })
}

pub fn download_client() -> Result<&'static reqwest::Client, AppCommandError> {
    DOWNLOAD_HTTP_CLIENT.as_ref().map_err(|err| {
        AppCommandError::network("Failed to initialize update download client")
            .with_detail(err.clone())
    })
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
pub struct LatestManifest {
    pub version: String,
    #[serde(default)]
    pub notes: Option<String>,
    #[serde(default)]
    pub pub_date: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GithubLatestRelease {
    tag_name: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    published_at: Option<String>,
}

fn manifest_from_github_release(
    release: GithubLatestRelease,
) -> Result<LatestManifest, AppCommandError> {
    let version = release.tag_name.trim().to_string();
    if version.is_empty() {
        return Err(AppCommandError::network(format!(
            "Update release response from {UPDATE_RELEASE_API_URL} is missing tag_name"
        )));
    }
    Ok(LatestManifest {
        version,
        notes: release.body,
        pub_date: release.published_at,
    })
}

fn parse_release_tag_from_redirect_url(location: &str) -> Option<String> {
    let without_fragment = location.split('#').next().unwrap_or(location);
    let without_query = without_fragment
        .split('?')
        .next()
        .unwrap_or(without_fragment);
    let (_, tag) = without_query.rsplit_once("/releases/tag/")?;
    let tag = tag.trim().trim_end_matches('/');
    if tag.is_empty() || tag.contains('/') {
        return None;
    }
    Some(tag.to_string())
}

async fn fetch_latest_via_redirect() -> Result<LatestManifest, AppCommandError> {
    let client = no_redirect_client()?;
    let response = client.get(UPDATE_RELEASE_PAGE_URL).send().await.map_err(|e| {
        AppCommandError::network("Failed to check latest release page").with_detail(e.to_string())
    })?;

    if !response.status().is_redirection() {
        return Err(AppCommandError::network(format!(
            "Update release page ({UPDATE_RELEASE_PAGE_URL}) returned status {}",
            response.status()
        )));
    }

    let location = response
        .headers()
        .get(LOCATION)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| {
            AppCommandError::network(format!(
                "Update release page ({UPDATE_RELEASE_PAGE_URL}) missing redirect location"
            ))
        })?;

    let tag = parse_release_tag_from_redirect_url(location).ok_or_else(|| {
        AppCommandError::network(format!(
            "Update release page ({UPDATE_RELEASE_PAGE_URL}) redirected to unexpected location"
        ))
        .with_detail(location.to_string())
    })?;

    Ok(LatestManifest {
        version: tag,
        notes: None,
        pub_date: None,
    })
}

pub async fn fetch_latest_manifest() -> Result<LatestManifest, AppCommandError> {
    let client = manifest_client()?;
    let response = client
        .get(UPDATE_RELEASE_API_URL)
        .header(ACCEPT, "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .send()
        .await
        .map_err(|e| {
            AppCommandError::network("Failed to fetch latest release").with_detail(e.to_string())
        })?;

    if matches!(
        response.status(),
        StatusCode::FORBIDDEN | StatusCode::TOO_MANY_REQUESTS
    ) {
        return fetch_latest_via_redirect().await;
    }

    if !response.status().is_success() {
        return Err(AppCommandError::network(format!(
            "Update release check ({UPDATE_RELEASE_API_URL}) returned status {}",
            response.status()
        )));
    }

    let release = response
        .json::<GithubLatestRelease>()
        .await
        .map_err(|e| {
            AppCommandError::network("Failed to parse latest release").with_detail(e.to_string())
        })?;

    manifest_from_github_release(release)
}

pub fn trim_v_prefix(v: &str) -> &str {
    v.strip_prefix('v').unwrap_or(v)
}

/// Strict-then-lenient version comparison. Prefer `semver` (handles
/// prerelease ordering correctly); fall back to plain inequality if either
/// side is not a clean semver string — that way an unexpected manifest
/// format still surfaces *something* rather than silently claiming
/// "already latest".
pub fn is_newer(latest: &str, current: &str) -> bool {
    use semver::Version;
    match (
        Version::parse(trim_v_prefix(latest)),
        Version::parse(trim_v_prefix(current)),
    ) {
        (Ok(l), Ok(c)) => l > c,
        _ => trim_v_prefix(latest) != trim_v_prefix(current),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newer_by_semver() {
        assert!(is_newer("0.14.12", "0.14.11"));
        assert!(is_newer("v1.0.0", "0.14.11"));
        assert!(!is_newer("0.14.11", "0.14.11"));
        assert!(!is_newer("0.14.10", "0.14.11"));
    }

    #[test]
    fn prerelease_ordering() {
        // A prerelease is older than its release per semver.
        assert!(is_newer("1.0.0", "1.0.0-rc.1"));
        assert!(!is_newer("1.0.0-rc.1", "1.0.0"));
    }

    #[test]
    fn fork_hw_version_format_is_supported() {
        assert!(is_newer("v0.53.1-hw", "0.53.0-hw"));
        assert!(is_newer("v0.54.0-hw", "0.53.0-hw"));
        assert!(is_newer("0.53.0-hw.1", "0.53.0-hw"));
        assert!(is_newer("v0.53.0-hw.2", "0.53.0-hw.1"));
        assert!(is_newer("v0.53.0-hw.10", "0.53.0-hw.2"));
        assert!(!is_newer("v0.53.0-hw", "0.53.0-hw"));
        assert!(!is_newer("0.53.0-hw", "0.53.0-hw"));
        assert!(!is_newer("v0.52.9-hw", "0.53.0-hw"));
    }

    #[test]
    fn v_prefix_is_ignored() {
        assert!(!is_newer("v0.14.11", "0.14.11"));
    }

    #[test]
    fn non_semver_falls_back_to_inequality() {
        assert!(is_newer("nightly-2", "nightly-1"));
        assert!(!is_newer("same", "same"));
    }

    #[test]
    fn parses_github_latest_release_payload() {
        let release: GithubLatestRelease = serde_json::from_str(
            r#"{
                "tag_name": "v0.53.0-hw",
                "body": "Release notes",
                "published_at": "2026-12-09T01:03:56Z"
            }"#,
        )
        .unwrap();
        let manifest = manifest_from_github_release(release).unwrap();
        assert_eq!(
            manifest,
            LatestManifest {
                version: "v0.53.0-hw".to_string(),
                notes: Some("Release notes".to_string()),
                pub_date: Some("2026-12-09T01:03:56Z".to_string()),
            }
        );
    }

    #[test]
    fn rejects_empty_github_tag_name() {
        let release = GithubLatestRelease {
            tag_name: "   ".to_string(),
            body: None,
            published_at: None,
        };
        assert!(manifest_from_github_release(release).is_err());
    }

    #[test]
    fn parses_release_tag_from_redirect_location() {
        assert_eq!(
            parse_release_tag_from_redirect_url(
                "https://github.com/stlyx/codeg/releases/tag/v0.53.0-hw"
            ),
            Some("v0.53.0-hw".to_string())
        );
        assert_eq!(
            parse_release_tag_from_redirect_url(
                "/stlyx/codeg/releases/tag/v0.54.0-hw/?foo=bar#top"
            ),
            Some("v0.54.0-hw".to_string())
        );
        assert_eq!(
            parse_release_tag_from_redirect_url("https://github.com/stlyx/codeg/releases"),
            None
        );
        assert_eq!(
            parse_release_tag_from_redirect_url(
                "https://github.com/stlyx/codeg/releases/tag/v0.53.0-hw/extra"
            ),
            None
        );
    }
}
