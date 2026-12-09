use std::fs;
use std::path::PathBuf;
use std::thread;
use std::time::Duration;

use serde::Deserialize;

use crate::logging;
use crate::startup;

const RELEASES_URL: &str = "https://api.github.com/repos/its-jani/magic-cursor/releases/latest";
const USER_AGENT: &str = "magic-cursor-updater";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateStatus {
    UpToDate {
        current: String,
    },
    UpdateAvailable {
        current: String,
        latest: String,
        asset_url: String,
    },
    Error(String),
}

#[derive(Debug, Deserialize)]
struct ReleaseResponse {
    tag_name: String,
    assets: Vec<ReleaseAsset>,
}

#[derive(Debug, Deserialize)]
struct ReleaseAsset {
    name: String,
    browser_download_url: String,
}

pub fn check_for_updates_async(on_done: impl FnOnce(UpdateStatus) + Send + 'static) {
    thread::Builder::new()
        .name("magic-cursor-update-check".to_string())
        .spawn(move || on_done(check_for_updates()))
        .ok();
}

pub fn check_for_updates() -> UpdateStatus {
    let current = env!("CARGO_PKG_VERSION").to_string();
    let client = match reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(15))
        .user_agent(USER_AGENT)
        .build()
    {
        Ok(c) => c,
        Err(err) => return UpdateStatus::Error(err.to_string()),
    };

    let resp = match client.get(RELEASES_URL).send() {
        Ok(r) => r,
        Err(err) => return UpdateStatus::Error(err.to_string()),
    };
    if !resp.status().is_success() {
        return UpdateStatus::Error(format!("GitHub API returned {}", resp.status()));
    }
    let release: ReleaseResponse = match resp.json() {
        Ok(r) => r,
        Err(err) => return UpdateStatus::Error(err.to_string()),
    };

    let latest = release.tag_name.trim_start_matches('v').to_string();
    if !is_newer(&latest, &current) {
        return UpdateStatus::UpToDate { current };
    }

    let asset_url = release
        .assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case("magic-cursor.exe"))
        .or_else(|| {
            release.assets.iter().find(|a| {
                std::path::Path::new(&a.name)
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
            })
        })
        .map(|a| a.browser_download_url.clone());

    match asset_url {
        Some(asset_url) => UpdateStatus::UpdateAvailable {
            current,
            latest,
            asset_url,
        },
        None => UpdateStatus::Error("No .exe asset found in latest release".to_string()),
    }
}

pub fn download_and_install(url: &str) -> Result<PathBuf, String> {
    let target = startup::durable_exe_path();
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }

    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(120))
        .user_agent(USER_AGENT)
        .build()
        .map_err(|e| e.to_string())?;
    let bytes = client
        .get(url)
        .send()
        .map_err(|e| e.to_string())?
        .error_for_status()
        .map_err(|e| e.to_string())?
        .bytes()
        .map_err(|e| e.to_string())?;

    let tmp = target.with_extension("exe.new");
    let old = target.with_extension("old.exe");
    fs::write(&tmp, &bytes).map_err(|e| e.to_string())?;

    if target.exists() {
        let _ = fs::remove_file(&old);
        fs::rename(&target, &old).map_err(|e| format!("could not move running exe aside: {e}"))?;
    }
    fs::rename(&tmp, &target).map_err(|e| format!("could not install new exe: {e}"))?;
    logging::info(format_args!(
        "updated magic-cursor binary at {}",
        target.display()
    ));
    Ok(target)
}

pub fn is_newer(latest: &str, current: &str) -> bool {
    parse_semver(latest) > parse_semver(current)
}

fn parse_semver(v: &str) -> (u64, u64, u64) {
    let mut parts = v.trim().trim_start_matches('v').split('.');
    let major = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    let minor = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    let patch = parts
        .next()
        .and_then(|p| p.split('-').next())
        .and_then(|p| p.parse().ok())
        .unwrap_or(0);
    (major, minor, patch)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_compare_works() {
        assert!(is_newer("1.3.0", "1.2.0"));
        assert!(is_newer("2.0.0", "1.9.9"));
        assert!(!is_newer("1.2.0", "1.2.0"));
        assert!(!is_newer("1.2.0", "1.3.0"));
    }
}
