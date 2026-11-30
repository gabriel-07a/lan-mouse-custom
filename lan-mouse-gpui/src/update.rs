//! Update check against the project's GitHub releases.
//!
//! The Release workflow publishes two kinds of releases:
//! - a `v*` tag publishes an official release, offered to everyone;
//! - a manual run publishes a pre-release named `<name>-<short sha>`, offered
//!   only with "Receive test versions" on.
//!
//! A pre-release is newer when its commit differs from this build's and it was
//! published after this build's commit. The installer is downloaded, checked
//! against the release's `SHA256SUMS.txt` and handed to the system: the NSIS
//! wizard on Windows (keeping the user data), the package installer for a
//! `.deb` install on Linux. Other Linux installs get the release page.

use std::{io::Read, path::PathBuf, time::Duration};

use serde::Deserialize;
use sha2::{Digest, Sha256};

/// The repository releases come from.
const REPO: &str = "gabriel-07a/lan-mouse-custom";
/// Releases looked at; older ones cannot be the newest.
const PAGE_SIZE: usize = 20;
/// Larger downloads are refused (the installers are a few dozen MB).
const MAX_DOWNLOAD: u64 = 300 * 1024 * 1024;
const MAX_JSON: u64 = 4 * 1024 * 1024;
/// How often the frontend looks for a new version on its own.
pub(crate) const CHECK_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);

/// This build, as releases are compared against it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Build {
    pub(crate) version: (u64, u64, u64),
    /// short commit hash (7 characters) the build was made from
    pub(crate) commit: Option<String>,
    /// commit time, Unix seconds
    pub(crate) commit_time: Option<i64>,
}

impl Build {
    pub(crate) fn current() -> Self {
        Self {
            version: parse_version(env!("CARGO_PKG_VERSION")).unwrap_or_default(),
            commit: option_env!("LAN_MOUSE_BUILD_COMMIT")
                .filter(|c| !c.is_empty())
                .map(|c| c.chars().take(7).collect()),
            commit_time: option_env!("LAN_MOUSE_BUILD_COMMIT_TIME").and_then(|t| t.parse().ok()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Asset {
    pub(crate) name: String,
    pub(crate) url: String,
    pub(crate) size: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Release {
    pub(crate) tag: String,
    pub(crate) prerelease: bool,
    /// Unix seconds
    pub(crate) published: i64,
    pub(crate) page: String,
    pub(crate) assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct ApiRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    published_at: Option<String>,
    html_url: String,
    #[serde(default)]
    assets: Vec<ApiAsset>,
}

#[derive(Deserialize)]
struct ApiAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: u64,
}

/// `vX.Y.Z` or `X.Y.Z`.
pub(crate) fn parse_version(text: &str) -> Option<(u64, u64, u64)> {
    let mut parts = text.trim().trim_start_matches('v').split('.');
    let version = (
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
    );
    parts.next().is_none().then_some(version)
}

/// `2026-11-30T00:45:59Z` as Unix seconds.
pub(crate) fn parse_time(text: &str) -> Option<i64> {
    let text = text.trim().strip_suffix('Z')?;
    let (date, time) = text.split_once('T')?;
    let mut date = date.split('-').map(|p| p.parse::<i64>());
    let (y, m, d) = (date.next()?.ok()?, date.next()?.ok()?, date.next()?.ok()?);
    let mut time = time.split(':').map(|p| p.parse::<i64>());
    let (hh, mm, ss) = (time.next()?.ok()?, time.next()?.ok()?, time.next()?.ok()?);
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    // Days from the civil date (Howard Hinnant's algorithm).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + hh * 3600 + mm * 60 + ss)
}

/// The commit a test release was built from: the tag ends with `-<sha>`.
fn tag_commit(tag: &str) -> Option<&str> {
    let (_, sha) = tag.rsplit_once('-')?;
    (sha.len() >= 7 && sha.chars().all(|c| c.is_ascii_hexdigit())).then_some(sha)
}

/// Whether `release` is a newer build than `build`.
fn is_newer(release: &Release, build: &Build) -> bool {
    if !release.prerelease {
        return parse_version(&release.tag).is_some_and(|v| v > build.version);
    }
    let Some(sha) = tag_commit(&release.tag) else {
        return false;
    };
    let same_commit = build
        .commit
        .as_deref()
        .is_some_and(|ours| sha.starts_with(ours) || ours.starts_with(sha));
    !same_commit && build.commit_time.is_some_and(|t| release.published > t)
}

/// The release to offer, if any: the most recently published newer one,
/// test releases only when asked for.
pub(crate) fn choose(releases: &[Release], build: &Build, test_versions: bool) -> Option<Release> {
    releases
        .iter()
        .filter(|r| test_versions || !r.prerelease)
        .filter(|r| is_newer(r, build))
        .max_by_key(|r| r.published)
        .cloned()
}

fn agent(timeout: Duration) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_global(Some(timeout))
        .build()
        .into()
}

fn get(url: &str, timeout: Duration, limit: u64) -> Result<Vec<u8>, String> {
    let mut response = agent(timeout)
        .get(url)
        .header(
            "User-Agent",
            concat!("lan-mouse-updater/", env!("CARGO_PKG_VERSION")),
        )
        .header("Accept", "application/vnd.github+json")
        .call()
        .map_err(|e| e.to_string())?;
    let mut bytes = Vec::new();
    response
        .body_mut()
        .as_reader()
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > limit {
        return Err("download larger than expected".into());
    }
    Ok(bytes)
}

/// The releases of the project, newest first (drafts left out).
pub(crate) fn fetch_releases() -> Result<Vec<Release>, String> {
    let url = format!("https://api.github.com/repos/{REPO}/releases?per_page={PAGE_SIZE}");
    let body = get(&url, Duration::from_secs(30), MAX_JSON)?;
    let releases: Vec<ApiRelease> =
        serde_json::from_slice(&body).map_err(|e| format!("unexpected answer: {e}"))?;
    Ok(releases
        .into_iter()
        .filter(|r| !r.draft)
        .map(|r| Release {
            published: r.published_at.as_deref().and_then(parse_time).unwrap_or(0),
            tag: r.tag_name,
            prerelease: r.prerelease,
            page: r.html_url,
            assets: r
                .assets
                .into_iter()
                .map(|a| Asset {
                    name: a.name,
                    url: a.browser_download_url,
                    size: a.size,
                })
                .collect(),
        })
        .collect())
}

/// `sha256sum` output: name -> lowercase hex digest.
pub(crate) fn parse_sums(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|line| {
            let (hash, name) = line.trim().split_once(char::is_whitespace)?;
            let name = name.trim().trim_start_matches('*');
            (hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit()))
                .then(|| (name.to_string(), hash.to_ascii_lowercase()))
        })
        .collect()
}

/// What installing does on this PC.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Method {
    /// download the installer, check it and open it
    Installer,
    /// open the release page in the browser
    Page,
}

pub(crate) fn method() -> Method {
    if cfg!(windows) {
        return Method::Installer;
    }
    // A .deb install lives in /usr; a hand-installed copy cannot be replaced
    // by a package, so it gets the page.
    let packaged = std::env::current_exe()
        .ok()
        .is_some_and(|exe| exe.starts_with("/usr"));
    if packaged {
        Method::Installer
    } else {
        Method::Page
    }
}

fn installer_asset(release: &Release) -> Option<&Asset> {
    release.assets.iter().find(|a| {
        if cfg!(windows) {
            a.name.ends_with("-setup-x86_64.exe")
        } else {
            a.name.ends_with("_amd64.deb")
        }
    })
}

/// Only files of this project's releases are downloaded.
fn trusted(url: &str) -> bool {
    url.starts_with(&format!("https://github.com/{REPO}/releases/download/"))
}

/// Download the installer of `release`, check it and open it. Returns the
/// file that was opened.
pub(crate) fn install(release: &Release) -> Result<PathBuf, String> {
    let asset = installer_asset(release).ok_or("this release has no installer for this PC")?;
    let sums = release
        .assets
        .iter()
        .find(|a| a.name == "SHA256SUMS.txt")
        .ok_or("this release has no checksums")?;
    if !trusted(&asset.url) || !trusted(&sums.url) {
        return Err("the download is not from the project's releases".into());
    }
    if asset.size > MAX_DOWNLOAD {
        return Err("the installer is larger than expected".into());
    }
    let sums = get(&sums.url, Duration::from_secs(60), MAX_JSON)?;
    let expected = parse_sums(&String::from_utf8_lossy(&sums))
        .into_iter()
        .find(|(name, _)| *name == asset.name)
        .map(|(_, hash)| hash)
        .ok_or("the installer is missing from the checksums")?;
    let bytes = get(&asset.url, Duration::from_secs(15 * 60), MAX_DOWNLOAD)?;
    let actual: String = Sha256::digest(&bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    if actual != expected {
        return Err("the downloaded installer does not match its checksum".into());
    }
    let dir = std::env::temp_dir().join("lan-mouse-update");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = dir.join(&asset.name);
    std::fs::write(&path, &bytes).map_err(|e| e.to_string())?;
    open_installer(&path)?;
    Ok(path)
}

#[cfg(windows)]
fn open_installer(path: &std::path::Path) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    // `start` goes through ShellExecute, which shows the UAC prompt the
    // installer needs. /KEEPUSERDATA keeps the configuration and pairings
    // (the installer would otherwise offer a clean start).
    std::process::Command::new("cmd")
        .args(["/C", "start", ""])
        .arg(path)
        .arg("/KEEPUSERDATA")
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map(drop)
        .map_err(|e| e.to_string())
}

#[cfg(not(windows))]
fn open_installer(path: &std::path::Path) -> Result<(), String> {
    open(&path.to_string_lossy())
}

/// Open a file or address with the system's default program.
pub(crate) fn open(target: &str) -> Result<(), String> {
    #[cfg(windows)]
    let mut command = {
        use std::os::windows::process::CommandExt;
        let mut command = std::process::Command::new("cmd");
        command
            .args(["/C", "start", "", target])
            .creation_flags(0x0800_0000);
        command
    };
    #[cfg(not(windows))]
    let mut command = {
        let mut command = std::process::Command::new("xdg-open");
        command.arg(target);
        command
    };
    command.spawn().map(drop).map_err(|e| e.to_string())
}

/// Frontend-only preference, stored next to the language choice.
pub(crate) fn load_test_versions() -> bool {
    settings_path()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .is_some_and(|text| text.trim() == "test")
}

pub(crate) fn save_test_versions(on: bool) {
    let Some(path) = settings_path() else {
        return;
    };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Err(e) = std::fs::write(&path, if on { "test\n" } else { "stable\n" }) {
        log::warn!("could not save the update channel: {e}");
    }
}

fn settings_path() -> Option<PathBuf> {
    #[cfg(windows)]
    let base = std::env::var_os("APPDATA").map(PathBuf::from);
    #[cfg(not(windows))]
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")));
    base.map(|base| base.join("lan-mouse").join("frontend-update-channel"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build() -> Build {
        Build {
            version: (0, 2, 22),
            commit: Some("ca2e271".into()),
            commit_time: parse_time("2026-11-29T21:40:00Z"),
        }
    }

    fn release(tag: &str, prerelease: bool, published: &str) -> Release {
        Release {
            tag: tag.into(),
            prerelease,
            published: parse_time(published).unwrap(),
            page: String::new(),
            assets: Vec::new(),
        }
    }

    #[test]
    fn times_and_versions_parse() {
        assert_eq!(parse_time("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_time("2026-11-30T00:45:59Z"), Some(1_795_999_559));
        assert_eq!(parse_time("2026-11-30T00:45:59+03:00"), None);
        assert_eq!(parse_version("v0.2.23"), Some((0, 2, 23)));
        assert_eq!(parse_version("main-ca2e271"), None);
        assert_eq!(parse_version("1.2.3.4"), None);
    }

    #[test]
    fn everyone_gets_only_newer_official_releases() {
        let releases = [
            release("main-1234abc", true, "2026-12-02T10:00:00Z"),
            release("v0.2.23", false, "2026-12-01T10:00:00Z"),
            release("v0.2.22", false, "2026-11-20T10:00:00Z"),
        ];
        let offer = choose(&releases, &build(), false).unwrap();
        assert_eq!(offer.tag, "v0.2.23");
        // Nothing newer: nothing offered.
        assert_eq!(choose(&releases[2..], &build(), false), None);
    }

    #[test]
    fn test_versions_add_newer_pre_releases_of_other_commits() {
        let releases = [
            release("main-1234abc", true, "2026-12-02T10:00:00Z"),
            release("v0.2.23", false, "2026-12-01T10:00:00Z"),
        ];
        assert_eq!(
            choose(&releases, &build(), true).unwrap().tag,
            "main-1234abc"
        );
        // The build this PC already runs, or one older than it, is not offered.
        let same = [release("layout-ca2e271", true, "2026-11-29T22:00:00Z")];
        assert_eq!(choose(&same, &build(), true), None);
        let older = [release("main-0000aaa", true, "2026-11-28T10:00:00Z")];
        assert_eq!(choose(&older, &build(), true), None);
        // Without a known build commit, test releases cannot be compared.
        let mut unknown = build();
        unknown.commit_time = None;
        assert_eq!(choose(&releases[..1], &unknown, true), None);
    }

    #[test]
    fn checksums_parse_like_sha256sum_prints_them() {
        let text = format!(
            "{}  lan-mouse-custom-setup-x86_64.exe\n{} *lan-mouse.zip\nnot a line\n",
            "a".repeat(64),
            "B".repeat(64)
        );
        assert_eq!(
            parse_sums(&text),
            vec![
                ("lan-mouse-custom-setup-x86_64.exe".into(), "a".repeat(64)),
                ("lan-mouse.zip".into(), "b".repeat(64)),
            ]
        );
    }

    /// Network: `cargo test -- --ignored fetches_the_real_releases`.
    #[test]
    #[ignore]
    fn fetches_the_real_releases() {
        let releases = fetch_releases().expect("GitHub answers");
        for r in &releases {
            println!(
                "{} prerelease={} published={} installer={:?}",
                r.tag,
                r.prerelease,
                r.published,
                installer_asset(r).map(|a| &a.name)
            );
        }
        println!(
            "offer (stable): {:?}",
            choose(&releases, &Build::current(), false).map(|r| r.tag)
        );
        println!(
            "offer (test): {:?}",
            choose(&releases, &Build::current(), true).map(|r| r.tag)
        );
        println!("build: {:?}", Build::current());
    }

    #[test]
    fn only_this_projects_release_files_are_trusted() {
        assert!(trusted(
            "https://github.com/gabriel-07a/lan-mouse-custom/releases/download/v0.2.23/x.exe"
        ));
        assert!(!trusted(
            "https://github.com/someone/else/releases/download/v1/x.exe"
        ));
        assert!(!trusted(
            "http://github.com/gabriel-07a/lan-mouse-custom/releases/download/v0.2.23/x.exe"
        ));
    }
}
