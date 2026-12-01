// Copyright (C) 2026 Boom-Box contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Minimal GitHub release checker for the standalone Windows app.

use std::process::Command;

use serde::Deserialize;

const RELEASES_API: &str =
    "https://api.github.com/repos/Duceowen/boom-box/releases/latest";

#[derive(Clone, Debug, Deserialize)]
struct GithubAsset {
    name: String,
    browser_download_url: String,
}

#[derive(Clone, Debug, Deserialize)]
struct GithubRelease {
    tag_name: String,
    html_url: String,
    assets: Vec<GithubAsset>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    pub version: String,
    pub page_url: String,
    pub download_url: String,
    pub download_name: String,
}

fn parse_version(text: &str) -> Vec<u32> {
    let trimmed = text.trim().trim_start_matches('v');
    trimmed
        .split('.')
        .take(3)
        .map(|part| part.parse::<u32>().unwrap_or(0))
        .collect()
}

/// True when `latest` is newer than `current`.
pub fn is_newer(latest: &str, current: &str) -> bool {
    let mut latest = parse_version(latest);
    let mut current = parse_version(current);
    let len = latest.len().max(current.len());
    latest.resize(len, 0);
    current.resize(len, 0);
    latest > current
}

/// Check GitHub for the newest release. Runs synchronously; the UI calls it on
/// a background thread.
pub fn check_latest() -> Result<Release, String> {
    let script = format!(
        "$ProgressPreference='SilentlyContinue'; (Invoke-RestMethod -Uri '{RELEASES_API}' -Headers @{{ 'User-Agent'='Boom-Box' }}) | ConvertTo-Json -Depth 8"
    );
    let output = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .output()
        .map_err(|err| format!("could not start update check: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            "update check failed".into()
        } else {
            stderr
        });
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let release: GithubRelease =
        serde_json::from_str(text.trim()).map_err(|err| format!("bad release response: {err}"))?;

    let preferred = release
        .assets
        .iter()
        .find(|asset| {
            asset.name.to_ascii_lowercase().contains("setup")
                && asset.name.to_ascii_lowercase().ends_with(".zip")
        })
        .or_else(|| {
            release
                .assets
                .iter()
                .find(|asset| asset.name.to_ascii_lowercase().ends_with(".zip"))
        });

    let (download_url, download_name) = match preferred {
        Some(asset) => (asset.browser_download_url.clone(), asset.name.clone()),
        None => (release.html_url.clone(), "release page".into()),
    };

    Ok(Release {
        version: release.tag_name,
        page_url: release.html_url,
        download_url,
        download_name,
    })
}

/// Open a URL in the default browser.
pub fn open_url(url: &str) -> Result<(), String> {
    if url.contains('"') || url.contains('\'') {
        return Err("unsafe update URL".into());
    }
    let script = format!("Start-Process '{url}'");
    Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .spawn()
        .map(|_| ())
        .map_err(|err| format!("could not open browser: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_comparison() {
        assert!(is_newer("v0.3.0", "0.2.0"));
        assert!(is_newer("0.2.1", "0.2.0"));
        assert!(!is_newer("0.2.0", "v0.2.0"));
        assert!(!is_newer("0.1.9", "0.2.0"));
    }
}
