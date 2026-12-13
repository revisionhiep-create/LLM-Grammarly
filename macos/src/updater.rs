use anyhow::{anyhow, bail, Context, Result};
use directories::UserDirs;
use reqwest::header::{ACCEPT, CONTENT_LENGTH, USER_AGENT};
use reqwest::redirect::Policy;
use reqwest::{StatusCode, Url};
use serde::Deserialize;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const LATEST_API_URL: &str =
    "https://api.github.com/repos/revisionhiep-create/LLM-Grammarly/releases/latest";
pub const LATEST_WEB_URL: &str =
    "https://github.com/revisionhiep-create/LLM-Grammarly/releases/latest";
pub const RELEASE_BASE_URL: &str =
    "https://github.com/revisionhiep-create/LLM-Grammarly/releases";
pub const EXPECTED_ASSET_NAME: &str = "LLM-Grammarly-macOS.dmg";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseInfo {
    pub tag: String,
    pub version: String,
    pub release_url: String,
    pub download_url: String,
    pub asset_size: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateCheckOutcome {
    UpToDate { current: String, latest: String },
    UpdateAvailable(ReleaseInfo),
}

#[derive(Debug, Clone)]
pub struct UpdateDownloadProgress {
    pub downloaded: u64,
    pub total: Option<u64>,
    pub speed_bps: f64,
}

#[derive(Debug, Deserialize)]
struct GitHubRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    assets: Vec<GitHubAsset>,
}

#[derive(Debug, Deserialize)]
struct GitHubAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: u64,
}

/// Parses a `X.Y.Z` or `vX.Y.Z` semantic version, rejecting prerelease tags like `-beta.1`.
pub fn parse_semver(raw: &str) -> Option<(u64, u64, u64)> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix('v')
        .or_else(|| stripped_upper_v(trimmed))
        .unwrap_or(trimmed);
    let no_build = stripped.split('+').next()?.trim();
    if no_build.is_empty() || no_build.contains('-') {
        return None;
    }
    let mut parts = no_build.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

fn stripped_upper_v(s: &str) -> Option<&str> {
    s.strip_prefix('V')
}

pub fn is_newer_version(current: &str, latest: &str) -> bool {
    match (parse_semver(current), parse_semver(latest)) {
        (Some(cur), Some(lat)) => lat > cur,
        _ => false,
    }
}

pub fn is_trusted_github_url(raw: &str) -> bool {
    let Ok(url) = Url::parse(raw.trim()) else {
        return false;
    };
    if url.scheme() != "https" {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    let lower = host.to_ascii_lowercase();
    lower == "github.com"
        || lower == "api.github.com"
        || lower == "objects.githubusercontent.com"
        || lower == "release-assets.githubusercontent.com"
        || lower.ends_with(".githubusercontent.com")
}

fn build_http_client(timeout: Option<Duration>) -> Result<reqwest::blocking::Client> {
    let policy = Policy::custom(|attempt| {
        if attempt.previous().len() >= 10 {
            attempt.error("Too many redirects while contacting GitHub")
        } else if is_trusted_github_url(attempt.url().as_str()) {
            attempt.follow()
        } else {
            let bad_url = attempt.url().to_string();
            attempt.error(format!("Blocked redirect to untrusted host: {bad_url}"))
        }
    });
    let mut builder = reqwest::blocking::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .redirect(policy)
        .user_agent(format!("LLM-Grammarly/{}", env!("CARGO_PKG_VERSION")));
    if let Some(t) = timeout {
        builder = builder.timeout(t);
    }
    builder
        .build()
        .context("Failed to initialize HTTP client for update check")
}

pub fn parse_github_release_json(body: &str, expected_asset: &str) -> Result<ReleaseInfo> {
    let rel: GitHubRelease =
        serde_json::from_str(body).context("Unexpected response format from GitHub Releases API")?;
    if rel.draft || rel.prerelease {
        bail!("Latest release {} is not a stable release", rel.tag_name);
    }
    let (maj, min, pat) = parse_semver(&rel.tag_name)
        .ok_or_else(|| anyhow!("Unrecognized release version tag: {}", rel.tag_name))?;
    let version = format!("{maj}.{min}.{pat}");
    let tag = if rel.tag_name.trim().starts_with('v') {
        rel.tag_name.trim().to_string()
    } else {
        format!("v{version}")
    };

    let asset = rel
        .assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case(expected_asset))
        .ok_or_else(|| {
            anyhow!("Release {tag} does not include {expected_asset} yet — try again in a few minutes.")
        })?;

    if !is_trusted_github_url(&asset.browser_download_url) {
        bail!(
            "Untrusted download URL returned for {expected_asset}: {}",
            asset.browser_download_url
        );
    }

    let release_url = if is_trusted_github_url(&rel.html_url) {
        rel.html_url
    } else {
        format!("{RELEASE_BASE_URL}/tag/{tag}")
    };

    Ok(ReleaseInfo {
        tag,
        version,
        release_url,
        download_url: asset.browser_download_url.clone(),
        asset_size: (asset.size > 0).then_some(asset.size),
    })
}

pub fn parse_tag_from_redirect_url(final_url: &str) -> Option<String> {
    let parsed = Url::parse(final_url.trim()).ok()?;
    if !is_trusted_github_url(final_url) {
        return None;
    }
    let path = parsed.path();
    let after = path.split("/releases/tag/").nth(1)?;
    let raw_tag = after.split(['/', '?', '#']).next()?.trim();
    let (maj, min, pat) = parse_semver(raw_tag)?;
    Some(format!("v{maj}.{min}.{pat}"))
}

fn check_via_web_fallback(client: &reqwest::blocking::Client) -> Result<ReleaseInfo> {
    let resp = client
        .get(LATEST_WEB_URL)
        .header(
            USER_AGENT,
            format!("LLM-Grammarly/{}", env!("CARGO_PKG_VERSION")),
        )
        .send()
        .context("Could not reach GitHub Releases")?;
    if !resp.status().is_success() {
        bail!("GitHub Releases returned HTTP {}", resp.status().as_u16());
    }
    let final_url = resp.url().as_str().to_string();
    let tag = parse_tag_from_redirect_url(&final_url)
        .ok_or_else(|| anyhow!("Could not determine latest version from GitHub Releases"))?;
    let (maj, min, pat) = parse_semver(&tag).unwrap();
    let version = format!("{maj}.{min}.{pat}");
    let release_url = format!("{RELEASE_BASE_URL}/tag/{tag}");
    let download_url = format!("{RELEASE_BASE_URL}/download/{tag}/{EXPECTED_ASSET_NAME}");

    let head = client
        .head(&download_url)
        .send()
        .context("Failed to check release asset availability")?;
    if !head.status().is_success() {
        bail!("Release {tag} does not include {EXPECTED_ASSET_NAME} yet — try again in a few minutes.");
    }
    let asset_size = head
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&n| n > 0);

    Ok(ReleaseInfo {
        tag,
        version,
        release_url,
        download_url,
        asset_size,
    })
}

pub fn check_for_updates(current_version: &str) -> Result<UpdateCheckOutcome> {
    let client = build_http_client(Some(Duration::from_secs(15)))?;
    let resp = client
        .get(LATEST_API_URL)
        .header(ACCEPT, "application/vnd.github+json")
        .send()
        .context("Could not reach GitHub to check for updates")?;

    let info = match resp.status() {
        StatusCode::OK => {
            let body = resp
                .text()
                .context("Failed reading GitHub Releases response")?;
            parse_github_release_json(&body, EXPECTED_ASSET_NAME)?
        }
        StatusCode::FORBIDDEN | StatusCode::TOO_MANY_REQUESTS => check_via_web_fallback(&client)?,
        status => {
            bail!("GitHub update check failed with HTTP {}", status.as_u16());
        }
    };

    if is_newer_version(current_version, &info.version) {
        Ok(UpdateCheckOutcome::UpdateAvailable(info))
    } else {
        Ok(UpdateCheckOutcome::UpToDate {
            current: current_version.trim().trim_start_matches(['v', 'V']).to_string(),
            latest: info.version,
        })
    }
}

pub fn default_update_download_dir() -> PathBuf {
    if let Some(dirs) = UserDirs::new() {
        if let Some(dl) = dirs.download_dir() {
            return dl.to_path_buf();
        }
        return dirs.home_dir().join("Downloads");
    }
    std::env::temp_dir()
}

pub fn resolve_update_dest_path(dir: &Path, version: &str) -> PathBuf {
    let base = format!("LLM-Grammarly-v{version}-macOS.dmg");
    let first = dir.join(&base);
    if !first.exists() {
        return first;
    }
    for n in 1..=99 {
        let candidate = dir.join(format!("LLM-Grammarly-v{version}-macOS ({n}).dmg"));
        if !candidate.exists() {
            return candidate;
        }
    }
    first
}

fn validate_update_file_header(head: &[u8]) -> Result<()> {
    if head.is_empty() {
        bail!("Downloaded file is empty");
    }
    let prefix = String::from_utf8_lossy(&head[..head.len().min(32)]).to_ascii_lowercase();
    let trimmed = prefix.trim_start();
    if trimmed.starts_with("<html") || trimmed.starts_with("<!doc") {
        bail!("Downloaded file was an HTML error page instead of a .dmg image");
    }
    Ok(())
}

pub fn download_update(
    info: &ReleaseInfo,
    cancel: Arc<AtomicBool>,
    mut on_progress: impl FnMut(UpdateDownloadProgress),
) -> Result<PathBuf> {
    if !is_trusted_github_url(&info.download_url) {
        bail!("Blocked untrusted update URL: {}", info.download_url);
    }

    let dir = default_update_download_dir();
    fs::create_dir_all(&dir)
        .with_context(|| format!("Failed to create download folder {}", dir.display()))?;
    let dest = resolve_update_dest_path(&dir, &info.version);
    let mut part_os = dest.as_os_str().to_os_string();
    part_os.push(".part");
    let part_path = PathBuf::from(part_os);
    let _ = fs::remove_file(&part_path);

    let client = build_http_client(None)?;
    let mut resp = client
        .get(&info.download_url)
        .send()
        .context("Failed to connect to GitHub to download update")?;
    if !resp.status().is_success() {
        bail!("Update download failed with HTTP {}", resp.status().as_u16());
    }

    let total = resp
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&n| n > 0)
        .or(info.asset_size);

    let mut out = File::create(&part_path)
        .with_context(|| format!("Could not create {}", part_path.display()))?;

    let result: Result<u64> = (|| {
        let mut buf = [0u8; 64 * 1024];
        let mut head = Vec::with_capacity(64);
        let mut downloaded = 0u64;
        let started = Instant::now();
        let mut last_emit = Instant::now() - Duration::from_millis(200);

        loop {
            if cancel.load(Ordering::Relaxed) {
                bail!("Update download cancelled");
            }
            let n = resp
                .read(&mut buf)
                .context("Network error while downloading update")?;
            if n == 0 {
                break;
            }
            if cancel.load(Ordering::Relaxed) {
                bail!("Update download cancelled");
            }
            out.write_all(&buf[..n])
                .context("Failed writing update file to disk")?;
            if head.len() < 64 {
                let take = (64 - head.len()).min(n);
                head.extend_from_slice(&buf[..take]);
            }
            downloaded += n as u64;

            if last_emit.elapsed() >= Duration::from_millis(120) {
                last_emit = Instant::now();
                let secs = started.elapsed().as_secs_f64().max(0.001);
                on_progress(UpdateDownloadProgress {
                    downloaded,
                    total,
                    speed_bps: downloaded as f64 / secs,
                });
            }
        }

        out.flush().context("Failed flushing update file to disk")?;
        if downloaded < 65_536 {
            bail!("Downloaded file is unexpectedly small ({downloaded} bytes)");
        }
        validate_update_file_header(&head)?;
        let secs = started.elapsed().as_secs_f64().max(0.001);
        on_progress(UpdateDownloadProgress {
            downloaded,
            total,
            speed_bps: downloaded as f64 / secs,
        });
        Ok(downloaded)
    })();

    drop(out);
    if let Err(err) = result {
        let _ = fs::remove_file(&part_path);
        return Err(err);
    }

    fs::rename(&part_path, &dest).with_context(|| {
        let _ = fs::remove_file(&part_path);
        format!("Failed saving update to {}", dest.display())
    })?;

    Ok(dest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_semver_and_is_newer_handle_numeric_ordering_and_reject_prereleases() {
        assert_eq!(parse_semver("1.6.1"), Some((1, 6, 1)));
        assert_eq!(parse_semver(" v1.10.2 "), Some((1, 10, 2)));
        assert_eq!(parse_semver("V2.0.0+build12"), Some((2, 0, 0)));
        assert_eq!(parse_semver("v1.7.0-beta.1"), None);
        assert_eq!(parse_semver("1.6"), None);

        assert!(is_newer_version("1.9.0", "1.10.0"));
        assert!(is_newer_version("1.6.0", "v1.6.1"));
        assert!(!is_newer_version("1.6.1", "v1.6.1"));
        assert!(!is_newer_version("1.6.2", "v1.6.1"));
        assert!(!is_newer_version("1.6.0", "v1.7.0-rc1"));
    }

    #[test]
    fn trusted_github_url_filter_allows_github_https_and_rejects_untrusted() {
        assert!(is_trusted_github_url(
            "https://github.com/revisionhiep-create/LLM-Grammarly/releases/latest"
        ));
        assert!(is_trusted_github_url(
            "https://api.github.com/repos/revisionhiep-create/LLM-Grammarly/releases/latest"
        ));
        assert!(is_trusted_github_url(
            "https://objects.githubusercontent.com/github-production-release-asset-123/foo"
        ));
        assert!(!is_trusted_github_url("http://github.com/foo"));
        assert!(!is_trusted_github_url("https://evil-github.com/foo.dmg"));
        assert!(!is_trusted_github_url("file:///Applications/Calculator.app"));
    }

    #[test]
    fn parse_github_release_json_picks_platform_asset_and_handles_missing_asset() {
        let json = r#"{
            "tag_name": "v1.6.1",
            "draft": false,
            "prerelease": false,
            "html_url": "https://github.com/revisionhiep-create/LLM-Grammarly/releases/tag/v1.6.1",
            "assets": [
                {
                    "name": "LLM-Grammarly-macOS.dmg",
                    "browser_download_url": "https://github.com/revisionhiep-create/LLM-Grammarly/releases/download/v1.6.1/LLM-Grammarly-macOS.dmg",
                    "size": 52000000
                },
                {
                    "name": "LLM-Grammarly.exe",
                    "browser_download_url": "https://github.com/revisionhiep-create/LLM-Grammarly/releases/download/v1.6.1/LLM-Grammarly.exe",
                    "size": 58000000
                }
            ]
        }"#;
        let info = parse_github_release_json(json, EXPECTED_ASSET_NAME).unwrap();
        assert_eq!(info.tag, "v1.6.1");
        assert_eq!(info.version, "1.6.1");
        assert_eq!(info.asset_size, Some(52_000_000));
        assert!(info.download_url.ends_with("/LLM-Grammarly-macOS.dmg"));

        let missing = parse_github_release_json(json, "MissingAsset.zip").unwrap_err();
        assert!(missing.to_string().contains("does not include MissingAsset.zip"));
    }

    #[test]
    fn parse_tag_from_redirect_url_extracts_valid_semver_tags() {
        assert_eq!(
            parse_tag_from_redirect_url(
                "https://github.com/revisionhiep-create/LLM-Grammarly/releases/tag/v1.6.1"
            ),
            Some("v1.6.1".to_string())
        );
        assert_eq!(
            parse_tag_from_redirect_url(
                "https://github.com/revisionhiep-create/LLM-Grammarly/releases/tag/v1.7.0-rc1"
            ),
            None
        );
        assert_eq!(
            parse_tag_from_redirect_url("https://example.com/releases/tag/v1.6.1"),
            None
        );
    }

    #[test]
    fn resolve_update_dest_path_avoids_overwriting_existing_downloads() {
        let dir = std::env::temp_dir().join(format!("kbllm_update_dest_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let p1 = resolve_update_dest_path(&dir, "1.6.1");
        assert_eq!(p1.file_name().unwrap(), "LLM-Grammarly-v1.6.1-macOS.dmg");
        fs::write(&p1, b"existing").unwrap();

        let p2 = resolve_update_dest_path(&dir, "1.6.1");
        assert_eq!(
            p2.file_name().unwrap(),
            "LLM-Grammarly-v1.6.1-macOS (1).dmg"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn validate_update_file_header_accepts_valid_and_rejects_html() {
        assert!(validate_update_file_header(b"xar!\x00\x1c").is_ok());
        assert!(validate_update_file_header(b"<!DOCTYPE html><html>").is_err());
        assert!(validate_update_file_header(b"").is_err());
    }
}
