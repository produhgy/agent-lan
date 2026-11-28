//! Check GitHub for a newer published release and replace this program
//! with it. There is no central server to ask, so the public release
//! list is the source of truth.

use crate::client::Client;
use crate::store;
use serde_json::Value;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

const REPO: &str = "produhgy/agent-lan";
const CURRENT: &str = env!("CARGO_PKG_VERSION");
/// How long a status check may reuse the last answer from GitHub.
const CACHE_MS: u64 = 12 * 60 * 60 * 1000;

/// The file name published for this operating system.
fn asset_name() -> Option<&'static str> {
    #[cfg(all(windows, target_arch = "x86_64"))]
    {
        return Some("agent-lan-windows-x86_64.exe");
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        return Some("agent-lan-linux-x86_64");
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        return Some("agent-lan-macos-aarch64");
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        return Some("agent-lan-macos-x86_64");
    }
    #[allow(unreachable_code)]
    None
}

fn http() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(5))
        .timeout(Duration::from_secs(60))
        .build()
}

/// "v0.1.0" or "0.1.0" becomes [0, 1, 0].
pub fn parse_version(raw: &str) -> Option<[u64; 3]> {
    let text = raw.trim().trim_start_matches('v');
    let mut parts = text.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch: String = parts
        .next()?
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    if patch.is_empty() || parts.next().is_some() {
        return None;
    }
    Some([major, minor, patch.parse().ok()?])
}

pub fn is_newer(latest: [u64; 3], current: [u64; 3]) -> bool {
    latest > current
}

struct Release {
    version: String,
    numbers: [u64; 3],
    asset_url: Option<String>,
    page: String,
}

fn release_page(tag: &str) -> String {
    format!("https://github.com/{REPO}/releases/tag/{tag}")
}

fn allowed_download(url: &str) -> bool {
    let rest = url.strip_prefix("https://github.com/").unwrap_or("");
    rest.starts_with(&format!("{REPO}/releases/download/"))
}

fn fetch_latest() -> Result<Release, String> {
    let url = format!("https://api.github.com/repos/{REPO}/releases/latest");
    let response = http()
        .get(&url)
        .set("User-Agent", "agent-lan")
        .set("Accept", "application/vnd.github+json")
        .timeout(Duration::from_secs(15))
        .call()
        .map_err(|err| match err {
            ureq::Error::Status(404, _) => {
                format!("no release has been published at github.com/{REPO} yet")
            }
            ureq::Error::Status(code, _) => format!("GitHub answered {code}"),
            other => format!("could not reach GitHub ({other})"),
        })?;
    let body = response
        .into_string()
        .map_err(|err| format!("could not read GitHub's answer ({err})"))?;
    let value: Value = serde_json::from_str(&body)
        .map_err(|err| format!("could not read GitHub's answer ({err})"))?;
    let tag = value["tag_name"].as_str().unwrap_or("").to_string();
    let numbers = parse_version(&tag).ok_or_else(|| format!("the release tag '{tag}' is not a version"))?;
    let wanted = asset_name();
    let asset_url = value["assets"]
        .as_array()
        .and_then(|assets| {
            assets.iter().find(|asset| {
                wanted.is_some_and(|name| asset["name"].as_str() == Some(name))
            })
        })
        .and_then(|asset| asset["browser_download_url"].as_str())
        .filter(|url| allowed_download(url))
        .map(str::to_string);
    let version = tag.trim_start_matches('v').to_string();
    Ok(Release { version, numbers, asset_url, page: release_page(&tag) })
}

fn cache_path() -> PathBuf {
    store::data_dir().join("update.json")
}

fn remember(latest: &str, newer: bool) {
    let dir = store::data_dir();
    if fs::create_dir_all(&dir).is_err() {
        return;
    }
    let value = serde_json::json!({
        "checked": crate::util::now_ms(),
        "latest": latest,
        "newer": newer,
    });
    let _ = store::write_json(&cache_path(), &value);
}

/// Read the last check without contacting GitHub.
pub fn cached_only() -> Option<String> {
    let cached = store::read_json::<Value>(&cache_path())?;
    if cached["newer"] == true {
        cached["latest"].as_str().map(str::to_string)
    } else {
        None
    }
}

/// Ask GitHub what the newest release is and remember the answer.
pub fn refresh_cache() {
    if let Ok(release) = fetch_latest() {
        let current = parse_version(CURRENT).unwrap_or([0, 0, 0]);
        remember(&release.version, is_newer(release.numbers, current));
    }
}

/// The version string from a recent check, when it was newer than this one.
pub fn cached_newer() -> Option<String> {
    let path = cache_path();
    let cached = store::read_json::<Value>(&path);
    let fresh = cached.as_ref().is_some_and(|v| {
        crate::util::now_ms().saturating_sub(v["checked"].as_u64().unwrap_or(0)) < CACHE_MS
    });
    let cached = if fresh {
        cached
    } else {
        match fetch_latest() {
            Ok(release) => {
                let current = parse_version(CURRENT).unwrap_or([0, 0, 0]);
                let newer = is_newer(release.numbers, current);
                remember(&release.version, newer);
                store::read_json::<Value>(&path)
            }
            Err(_) => cached,
        }
    };
    cached.and_then(|v| {
        if v["newer"] == true {
            v["latest"].as_str().map(str::to_string)
        } else {
            None
        }
    })
}

fn download(url: &str, dest: &Path) -> Result<(), String> {
    if !allowed_download(url) {
        return Err("the download address is not this project's GitHub release".to_string());
    }
    let response = http()
        .get(url)
        .set("User-Agent", "agent-lan")
        .call()
        .map_err(|_| "could not download the new version".to_string())?;
    let mut file = File::create(dest).map_err(|err| format!("could not save the download ({err})"))?;
    let mut reader = response.into_reader();
    let bytes = std::io::copy(&mut reader, &mut file)
        .map_err(|err| format!("the download stopped ({err})"))?;
    file.flush().ok();
    if bytes < 100_000 {
        let _ = fs::remove_file(dest);
        return Err("the downloaded file is too small to be agent-lan".to_string());
    }
    #[cfg(windows)]
    {
        let head = fs::read(dest).unwrap_or_default();
        if head.len() < 2 || head[0] != b'M' || head[1] != b'Z' {
            let _ = fs::remove_file(dest);
            return Err("the downloaded file is not a Windows program".to_string());
        }
    }
    Ok(())
}

fn install_target() -> Result<PathBuf, String> {
    if let Ok(target) = std::env::var("AGENT_LAN_UPDATE_TARGET") {
        if !target.trim().is_empty() {
            return Ok(PathBuf::from(target));
        }
    }
    std::env::current_exe().map_err(|err| format!("could not find this program ({err})"))
}

fn replace_program(new_file: &Path) -> Result<PathBuf, String> {
    let current = install_target()?;
    let backup = current.with_extension("old");
    let _ = fs::remove_file(&backup);
    fs::rename(&current, &backup).map_err(|err| {
        format!(
            "could not move the current program aside ({err}). Close copies that are still starting, then run update again."
        )
    })?;
    if let Err(err) = fs::rename(new_file, &current) {
        let _ = fs::rename(&backup, &current);
        return Err(format!("could not install the new program ({err})"));
    }
    Ok(current)
}

/// The running program file is locked, so the real install has to be a
/// second copy. That copy can replace the original after this process exits.
fn relaunch_unlocked(json: bool) -> Result<(), String> {
    let current = std::env::current_exe().map_err(|err| format!("could not find this program ({err})"))?;
    let dir = store::data_dir();
    fs::create_dir_all(&dir).map_err(|err| format!("could not create {}: {err}", dir.display()))?;
    if let Ok(entries) = fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with("agent-lan-updater-") {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
    let helper_name = if cfg!(windows) {
        format!("agent-lan-updater-{}.exe", std::process::id())
    } else {
        format!("agent-lan-updater-{}", std::process::id())
    };
    let helper = dir.join(helper_name);
    fs::copy(&current, &helper).map_err(|err| format!("could not prepare the updater ({err})"))?;
    let mut cmd = std::process::Command::new(&helper);
    cmd.arg("update");
    if json {
        cmd.arg("--json");
    }
    cmd.env("AGENT_LAN_UPDATER", "1");
    cmd.env("AGENT_LAN_UPDATE_TARGET", &current);
    cmd.stdin(std::process::Stdio::null());
    cmd.spawn().map_err(|err| format!("could not start the updater ({err})"))?;
    Ok(())
}

/// Check GitHub and install a newer release when there is one.
pub fn run(json: bool) -> Result<(), String> {
    if std::env::var("AGENT_LAN_UPDATER").ok().as_deref() != Some("1") {
        relaunch_unlocked(json)?;
        std::process::exit(0);
    }
    let release = fetch_latest()?;
    let current = parse_version(CURRENT).unwrap_or([0, 0, 0]);
    let newer = is_newer(release.numbers, current);
    remember(&release.version, newer);
    if !newer {
        if json {
            println!(
                "{}",
                serde_json::json!({
                    "ok": true, "updated": false, "current": CURRENT, "latest": release.version,
                })
            );
        } else {
            println!("You are on the latest version, {CURRENT}.");
        }
        return Ok(());
    }
    let Some(url) = release.asset_url else {
        return Err(format!(
            "version {} is published, but there is no download for this computer. Get it from {}",
            release.version, release.page
        ));
    };
    let dir = store::data_dir();
    fs::create_dir_all(&dir).map_err(|err| format!("could not create {}: {err}", dir.display()))?;
    let temp = dir.join("update-download");
    download(&url, &temp)?;

    let client = Client::new();
    let restart = client.ping();
    if restart {
        let _ = client.call("/api/shutdown", &serde_json::json!({}), Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(400));
    }
    let installed = replace_program(&temp)?;
    if restart {
        let _ = std::process::Command::new(&installed).arg("up").status();
    }
    if json {
        println!(
            "{}",
            serde_json::json!({
                "ok": true, "updated": true, "current": CURRENT, "latest": release.version,
            })
        );
    } else {
        println!("Updated to {}. This copy was {CURRENT}.", release.version);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_in_order() {
        assert_eq!(parse_version("v0.1.0"), Some([0, 1, 0]));
        assert_eq!(parse_version("1.2.3"), Some([1, 2, 3]));
        assert_eq!(parse_version("0.2.0-beta"), Some([0, 2, 0]));
        assert!(parse_version("0.1").is_none());
        assert!(is_newer([0, 1, 1], [0, 1, 0]));
        assert!(is_newer([0, 2, 0], [0, 1, 9]));
        assert!(!is_newer([0, 1, 0], [0, 1, 0]));
        assert!(!is_newer([0, 0, 9], [0, 1, 0]));
    }

    #[test]
    fn downloads_must_come_from_this_repo() {
        assert!(allowed_download(
            "https://github.com/produhgy/agent-lan/releases/download/v0.2.0/agent-lan-windows-x86_64.exe"
        ));
        assert!(!allowed_download("https://example.com/agent-lan.exe"));
        assert!(!allowed_download(
            "https://github.com/someone/agent-lan/releases/download/v0.2.0/agent-lan.exe"
        ));
    }
}
