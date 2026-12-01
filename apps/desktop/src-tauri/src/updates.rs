//! Update check.
//!
//! The Electron build uses `electron-updater` against `app-update.yml`
//! (`owner: zergfff`, `repo: PI-Desktop-fork`) and installs a signed NSIS
//! package. This shell reads the same repository's release feed and reports
//! "an update exists" honestly; downloading and installing stay with the
//! packaged installer until the Tauri bundle signs its own artefacts, so
//! `download`/`install` answer with the reason instead of pretending.

use serde::Serialize;
use serde_json::Value;

/// Matches `apps/desktop/src-tauri/tauri.conf.json`'s repository — the fork the
/// installed build's `resources/app-update.yml` points at.
const RELEASES_API: &str =
    "https://api.github.com/repos/zergfff/PI-Desktop-fork/releases?per_page=10";
pub const RELEASES_PAGE: &str = "https://github.com/zergfff/PI-Desktop-fork/releases";

#[derive(Debug, Clone, Serialize)]
pub struct Release {
    pub version: String,
    pub url: String,
    pub notes: Option<String>,
}

/// Last computed `UpdateState`, so `getState` is a cache read rather than a
/// network call and `dismiss` can return the same snapshot it modified.
#[derive(Default)]
pub struct Cache(pub tokio::sync::Mutex<serde_json::Value>);

/// Numeric comparison of `major.minor.patch`, with a prerelease (`-fork.49`)
/// ranking below the same numbers' release. Enough for the app's own scheme and
/// deliberately not a general semver implementation.
fn is_newer(candidate: &str, current: &str) -> bool {
    fn parts(version: &str) -> (Vec<u64>, bool) {
        let trimmed = version.trim_start_matches('v');
        let (numbers, prerelease) = match trimmed.split_once('-') {
            Some((head, tail)) => (head, !tail.is_empty()),
            None => (trimmed, false),
        };
        (
            numbers
                .split('.')
                .map(|part| part.parse::<u64>().unwrap_or(0))
                .collect(),
            prerelease,
        )
    }
    let (candidate_numbers, candidate_pre) = parts(candidate);
    let (current_numbers, current_pre) = parts(current);
    for index in 0..candidate_numbers.len().max(current_numbers.len()) {
        let left = candidate_numbers.get(index).copied().unwrap_or(0);
        let right = current_numbers.get(index).copied().unwrap_or(0);
        if left != right {
            return left > right;
        }
    }
    current_pre && !candidate_pre
}

pub async fn latest(current_version: &str) -> Result<Option<Release>, String> {
    let client = reqwest::Client::builder()
        .user_agent(format!("PI-Desktop/{current_version}"))
        .timeout(std::time::Duration::from_secs(20))
        .build()
        .map_err(|error| error.to_string())?;
    let response = client
        .get(RELEASES_API)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|error| format!("release feed unreachable: {error}"))?;
    if !response.status().is_success() {
        return Err(format!("release feed returned HTTP {}", response.status()));
    }
    let releases: Vec<Value> = response.json().await.map_err(|error| error.to_string())?;
    for release in releases {
        if release.get("draft").and_then(|v| v.as_bool()).unwrap_or(false) {
            continue;
        }
        let Some(tag) = release.get("tag_name").and_then(|v| v.as_str()) else {
            continue;
        };
        let version = tag.trim_start_matches('v').to_string();
        if !is_newer(&version, current_version) {
            continue;
        }
        return Ok(Some(Release {
            version,
            url: release
                .get("html_url")
                .and_then(|v| v.as_str())
                .unwrap_or(RELEASES_PAGE)
                .to_string(),
            notes: release
                .get("body")
                .and_then(|v| v.as_str())
                .map(|body| body.chars().take(4000).collect()),
        }));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::is_newer;

    #[test]
    fn ranks_prereleases_below_releases() {
        assert!(is_newer("0.25.0", "0.24.0"));
        // A finished release outranks the same numbers' prerelease …
        assert!(is_newer("0.24.0", "0.24.0-fork.49"));
        // … but another prerelease of the same numbers does not.
        assert!(!is_newer("0.24.0-fork.10", "0.24.0-fork.49"));
        assert!(is_newer("0.25.0-fork.1", "0.24.0-fork.49"));
        assert!(!is_newer("0.24.0-fork.49", "0.24.0-fork.49"));
    }
}
