//! Update check against the project's GitHub releases.
//!
//! The Release workflow publishes two channels (see `scripts/release.py`):
//! - stable releases `vX.Y.Z`, offered to everyone;
//! - betas `vX.Y.Z-beta.N`, offered only with "Receive test versions" on.
//!
//! Versions compare as SemVer, a beta before the release of its version. The
//! newest newer one is offered, with the summary of its notes (what comes
//! before [`NOTES_MARKER`]). Older test builds (`<name>-<sha>`) are not
//! releases of either channel and are ignored. The installer is downloaded, checked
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
/// Where the hand-written summary of release notes ends.
pub(crate) const NOTES_MARKER: &str = "<!-- changes -->";
/// Longest summary shown in the app.
const MAX_NOTES: usize = 2000;

/// A released version: `0.3.0`, or its beta `0.3.0-beta.2`, which comes
/// before it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) struct Version {
    pub(crate) major: u64,
    pub(crate) minor: u64,
    pub(crate) patch: u64,
    /// `None` for a stable release
    pub(crate) beta: Option<u64>,
}

impl Version {
    /// `vX.Y.Z`, `X.Y.Z` or either with `-beta.N`.
    pub(crate) fn parse(text: &str) -> Option<Self> {
        let text = text.trim().trim_start_matches('v');
        let (core, suffix) = match text.split_once('-') {
            Some((core, suffix)) => (core, Some(suffix)),
            None => (text, None),
        };
        let mut parts = core.split('.');
        let mut number = || parts.next()?.parse::<u64>().ok();
        let (major, minor, patch) = (number()?, number()?, number()?);
        if parts.next().is_some() {
            return None;
        }
        let beta = match suffix {
            None => None,
            Some(suffix) => Some(suffix.strip_prefix("beta.")?.parse().ok()?),
        };
        Some(Self {
            major,
            minor,
            patch,
            beta,
        })
    }

    fn key(&self) -> (u64, u64, u64, bool, u64) {
        // a stable release sorts after every beta of its version
        (
            self.major,
            self.minor,
            self.patch,
            self.beta.is_none(),
            self.beta.unwrap_or(0),
        )
    }

    /// `0.3.0` or `0.3.0 beta 2`.
    pub(crate) fn label(&self) -> String {
        let core = format!("{}.{}.{}", self.major, self.minor, self.patch);
        match self.beta {
            Some(beta) => format!("{core} beta {beta}"),
            None => core,
        }
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.key().cmp(&other.key())
    }
}

/// This build, as releases are compared against it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Build {
    pub(crate) version: Version,
    /// whether the Release workflow made it (a local build has no release)
    pub(crate) released: bool,
}

impl Build {
    pub(crate) fn current() -> Self {
        Self::from_release(
            option_env!("LAN_MOUSE_RELEASE_VERSION"),
            env!("CARGO_PKG_VERSION"),
        )
    }

    /// The build of `release` (set by the Release workflow), else a local
    /// build of `cargo_version`: it counts as older than every release of
    /// that version (beta 0), so any beta or the stable release is offered.
    fn from_release(release: Option<&str>, cargo_version: &str) -> Self {
        match release.and_then(Version::parse) {
            Some(version) => Self {
                version,
                released: true,
            },
            None => Self {
                version: Version {
                    beta: Some(0),
                    ..Version::parse(cargo_version).unwrap_or_default()
                },
                released: false,
            },
        }
    }

    /// How the app names this build: `0.3.0`, `0.3.0 beta 2`, or
    /// `0.3.0 (local build)`.
    pub(crate) fn label(&self, pt: bool) -> String {
        if self.released {
            return self.version.label();
        }
        let base = Version {
            beta: None,
            ..self.version
        };
        if pt {
            format!("{} (compilação local)", base.label())
        } else {
            format!("{} (local build)", base.label())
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
    /// `None` for anything that is not a release of either channel
    pub(crate) version: Option<Version>,
    /// the hand-written summary of its notes
    pub(crate) notes: String,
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
    body: Option<String>,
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

/// The hand-written summary of release notes: what comes before
/// [`NOTES_MARKER`], at most [`MAX_NOTES`] characters.
pub(crate) fn notes_summary(body: &str) -> String {
    let summary = body.split(NOTES_MARKER).next().unwrap_or_default().trim();
    if summary.chars().count() <= MAX_NOTES {
        return summary.to_string();
    }
    let cut: String = summary.chars().take(MAX_NOTES).collect();
    format!("{}…", cut.trim_end())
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

/// The release to offer, if any: the newest version newer than this build,
/// betas only when asked for.
pub(crate) fn choose(releases: &[Release], build: &Build, test_versions: bool) -> Option<Release> {
    releases
        .iter()
        .filter_map(|r| Some((r.version?, r)))
        .filter(|(version, _)| test_versions || version.beta.is_none())
        .filter(|(version, _)| *version > build.version)
        .max_by_key(|(version, _)| *version)
        .map(|(_, r)| r.clone())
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

/// Where releases are listed and downloaded from.
struct Source {
    api: String,
    /// prefix every download must have
    downloads: String,
}

impl Source {
    fn github() -> Self {
        Self {
            api: "https://api.github.com".into(),
            downloads: "https://github.com".into(),
        }
    }

    /// The tests run against a server of their own, see `tests::serve`.
    #[cfg(test)]
    fn current() -> Self {
        tests::source()
    }

    #[cfg(not(test))]
    fn current() -> Self {
        Self::github()
    }

    /// Only files of this project's releases are downloaded.
    fn trusts(&self, url: &str) -> bool {
        url.starts_with(&format!("{}/{REPO}/releases/download/", self.downloads))
    }
}

/// The releases of the project, newest first (drafts left out).
pub(crate) fn fetch_releases() -> Result<Vec<Release>, String> {
    fetch_releases_from(&Source::current())
}

fn fetch_releases_from(source: &Source) -> Result<Vec<Release>, String> {
    let url = format!("{}/repos/{REPO}/releases?per_page={PAGE_SIZE}", source.api);
    let body = get(&url, Duration::from_secs(30), MAX_JSON)?;
    let releases: Vec<ApiRelease> =
        serde_json::from_slice(&body).map_err(|e| format!("unexpected answer: {e}"))?;
    Ok(releases
        .into_iter()
        .filter(|r| !r.draft)
        .map(|r| Release {
            published: r.published_at.as_deref().and_then(parse_time).unwrap_or(0),
            version: Version::parse(&r.tag_name),
            notes: notes_summary(r.body.as_deref().unwrap_or_default()),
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

/// Download the installer of `release`, check it and open it. Returns the
/// file that was opened.
pub(crate) fn install(release: &Release) -> Result<PathBuf, String> {
    let asset = installer_asset(release).ok_or("this release has no installer for this PC")?;
    let sums = release
        .assets
        .iter()
        .find(|a| a.name == "SHA256SUMS.txt")
        .ok_or("this release has no checksums")?;
    let source = Source::current();
    if !source.trusts(&asset.url) || !source.trusts(&sums.url) {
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

#[cfg(all(windows, not(test)))]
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

#[cfg(any(not(windows), test))]
fn open_installer(path: &std::path::Path) -> Result<(), String> {
    open(&path.to_string_lossy())
}

/// Open a file or address with the system's default program.
#[cfg(test)]
pub(crate) fn open(target: &str) -> Result<(), String> {
    tests::OPENED.with_borrow_mut(|opened| opened.push(target.to_string()));
    Ok(())
}

/// Open a file or address with the system's default program.
#[cfg(not(test))]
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
    crate::preference_path("frontend-update-channel")
}

#[cfg(test)]
pub(crate) mod tests {
    use std::{
        cell::RefCell,
        io::{BufRead, BufReader, Write},
    };

    use super::*;

    thread_local! {
        /// What `open` would have opened.
        pub(crate) static OPENED: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
        /// Address of the server standing in for GitHub; nobody by default.
        static SERVER: RefCell<String> = RefCell::new("http://127.0.0.1:9".into());
    }

    pub(super) fn source() -> Source {
        let server = SERVER.with_borrow(Clone::clone);
        Source {
            api: server.clone(),
            downloads: server,
        }
    }

    /// A stand-in GitHub for this test's thread: `(path, status, body)`. A
    /// body shorter than announced is sent when `cut` is set. Returns its
    /// address.
    fn serve(pages: Vec<(String, u16, Vec<u8>)>, cut: bool) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = format!("http://{}", listener.local_addr().expect("address"));
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = BufReader::new(stream.expect("connection"));
                let mut request = String::new();
                stream.read_line(&mut request).expect("request");
                let mut line = String::new();
                while stream.read_line(&mut line).is_ok_and(|n| n > 2) {
                    line.clear();
                }
                let path = request.split(' ').nth(1).unwrap_or_default();
                let path = path.split('?').next().unwrap_or_default();
                let (status, body) = pages
                    .iter()
                    .find(|(page, ..)| page == path)
                    .map_or((404, &[][..]), |(_, status, body)| (*status, body));
                let mut stream = stream.into_inner();
                let sent = if cut { &body[..body.len() / 2] } else { body };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} x\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(sent);
            }
        });
        SERVER.set(address.clone());
        address
    }

    const INSTALLER: &str = if cfg!(windows) {
        "lan-mouse-custom-setup-x86_64.exe"
    } else {
        "lan-mouse-custom_9.0.0_amd64.deb"
    };

    fn download(name: &str) -> String {
        format!("/{REPO}/releases/download/v9.0.0/{name}")
    }

    /// Release v9.0.0 on a stand-in GitHub with this installer and
    /// checksums file, as the API lists it.
    fn publish(installer: &[u8], sums: String, cut: bool) -> Result<Release, String> {
        let pages = vec![
            (download(INSTALLER), 200, installer.to_vec()),
            (download("SHA256SUMS.txt"), 200, sums.into_bytes()),
        ];
        let downloads = serve(pages, cut);
        let asset = |name: &str| {
            serde_json::json!({
                "name": name,
                "browser_download_url": format!("{downloads}{}", download(name)),
                "size": installer.len(),
            })
        };
        let entry = |tag: &str, draft: bool| {
            serde_json::json!({
                "tag_name": tag, "prerelease": false, "draft": draft,
                "published_at": "2026-12-01T10:00:00Z", "html_url": format!("page of {tag}"),
                "assets": [asset(INSTALLER), asset("SHA256SUMS.txt")],
            })
        };
        let list = serde_json::json!([entry("v9.9.9", true), entry("v9.0.0", false)]);
        let api = serve(
            vec![(
                format!("/repos/{REPO}/releases"),
                200,
                list.to_string().into_bytes(),
            )],
            false,
        );
        let releases = fetch_releases_from(&Source {
            api,
            downloads: downloads.clone(),
        })?;
        SERVER.set(downloads);
        choose(&releases, &build("0.0.1"), false).ok_or("nothing offered".into())
    }

    fn sums_of(installer: &[u8]) -> String {
        let hash: String = Sha256::digest(installer)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        format!("{}  other.zip\n{hash}  {INSTALLER}\n", "0".repeat(64))
    }

    /// The whole way: the list, the newest official release (a draft is not
    /// one), its installer whole on disk, and opened.
    #[test]
    fn an_update_is_found_downloaded_checked_and_opened() {
        let installer = vec![7u8; 300_000];
        let release = publish(&installer, sums_of(&installer), false).expect("offer");
        assert_eq!(release.tag, "v9.0.0");
        let path = install(&release).expect("installed");
        assert_eq!(std::fs::read(&path).expect("the file"), installer);
        assert_eq!(OPENED.take(), [path.to_string_lossy()]);
        let _ = std::fs::remove_file(path);
    }

    /// Whatever is wrong with the download, nothing is opened.
    #[test]
    fn a_bad_download_is_never_opened() {
        let good = vec![7u8; 300_000];
        let cases = [
            (sums_of(b"another file"), false, "does not match"),
            (String::new(), false, "missing from the checksums"),
            (sums_of(&good), true, ""),
        ];
        for (sums, cut, why) in cases {
            let release = publish(&good, sums, cut).expect("offer");
            let error = install(&release).expect_err("installed");
            assert!(error.contains(why), "{error}");
        }

        let mut release = publish(&good, sums_of(&good), false).expect("offer");
        let mut elsewhere = release.clone();
        elsewhere.assets[0].url = "https://example.com/setup".into();
        let error = install(&elsewhere).expect_err("installed");
        assert!(error.contains("not from the project"), "{error}");

        let mut huge = release.clone();
        huge.assets[0].size = MAX_DOWNLOAD + 1;
        assert!(install(&huge).is_err());

        release.assets.pop();
        assert!(
            install(&release)
                .expect_err("installed")
                .contains("checksums")
        );
        release.assets.clear();
        assert!(
            install(&release)
                .expect_err("installed")
                .contains("no installer")
        );
        assert!(OPENED.take().is_empty());
    }

    /// GitHub out of reach, refusing (rate limit) or answering nonsense is an
    /// error to show, not "you are on the newest version".
    #[test]
    fn a_failed_check_is_an_error() {
        let page = format!("/repos/{REPO}/releases");
        for (status, body) in [(403, "[]"), (500, ""), (200, "<html>"), (200, "{}")] {
            serve(vec![(page.clone(), status, body.into())], false);
            assert!(fetch_releases().is_err(), "{status} {body}");
        }
        SERVER.set("http://127.0.0.1:9".into());
        assert!(fetch_releases().is_err());
    }

    fn build(release: &str) -> Build {
        Build::from_release(Some(release), "0.0.0")
    }

    fn release(tag: &str, published: &str) -> Release {
        Release {
            tag: tag.into(),
            version: Version::parse(tag),
            notes: String::new(),
            prerelease: tag.contains('-'),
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
        let v = |text| Version::parse(text);
        assert_eq!(
            v("v0.3.0-beta.2"),
            Some(Version {
                major: 0,
                minor: 3,
                patch: 0,
                beta: Some(2)
            })
        );
        for nonsense in [
            "main-ca2e271",
            "1.2.3.4",
            "v0.3.0-rc.1",
            "v0.3.0-beta.x",
            "v0.3",
        ] {
            assert_eq!(v(nonsense), None, "{nonsense}");
        }
        // betas count up and come before the release of their version
        let order = [
            "0.2.24",
            "0.3.0-beta.1",
            "0.3.0-beta.2",
            "0.3.0-beta.10",
            "0.3.0",
            "0.3.1-beta.1",
        ];
        let parsed: Vec<_> = order.iter().map(|t| v(t).unwrap()).collect();
        let mut sorted = parsed.clone();
        sorted.sort();
        assert_eq!(sorted, parsed);
        assert_eq!(v("v0.3.0-beta.2").unwrap().label(), "0.3.0 beta 2");
        assert_eq!(v("v0.3.0").unwrap().label(), "0.3.0");
    }

    #[test]
    fn a_local_build_is_older_than_every_release_of_its_version() {
        let local = Build::from_release(None, "0.3.0");
        assert!(!local.released);
        assert_eq!(local.label(true), "0.3.0 (compilação local)");
        let releases = [release("v0.3.0-beta.1", "2026-12-18T10:00:00Z")];
        assert_eq!(
            choose(&releases, &local, true).unwrap().tag,
            "v0.3.0-beta.1"
        );
        let released = build("0.3.0-beta.1");
        assert!(released.released);
        assert_eq!(released.label(false), "0.3.0 beta 1");
        assert_eq!(choose(&releases, &released, true), None);
    }

    #[test]
    fn everyone_gets_only_newer_stable_releases() {
        let releases = [
            release("v0.3.0-beta.1", "2026-12-18T10:00:00Z"),
            release("main-1234abc", "2026-12-19T10:00:00Z"),
            release("v0.2.24", "2026-12-08T10:00:00Z"),
            release("v0.2.23", "2026-12-01T10:00:00Z"),
        ];
        let offer = choose(&releases, &build("0.2.23"), false).unwrap();
        assert_eq!(offer.tag, "v0.2.24");
        // Nothing newer: nothing offered.
        assert_eq!(choose(&releases, &build("0.2.24"), false), None);
        // A beta user who turned test versions off waits for the release.
        assert_eq!(choose(&releases, &build("0.3.0-beta.1"), false), None);
        let stable = [release("v0.3.0", "2026-12-20T10:00:00Z")];
        assert_eq!(
            choose(&stable, &build("0.3.0-beta.1"), false).unwrap().tag,
            "v0.3.0"
        );
    }

    #[test]
    fn test_versions_add_newer_betas_by_version_not_by_date() {
        let releases = [
            // published later, but an older version (a fix on an old line)
            release("v0.2.25", "2026-12-21T10:00:00Z"),
            release("v0.3.0-beta.2", "2026-12-19T10:00:00Z"),
            release("v0.3.0-beta.1", "2026-12-18T10:00:00Z"),
            // old test builds are not releases of either channel
            release("main-55bea18", "2026-12-22T10:00:00Z"),
        ];
        let offer = choose(&releases, &build("0.2.24"), true).unwrap();
        assert_eq!(offer.tag, "v0.3.0-beta.2");
        assert_eq!(choose(&releases, &build("0.3.0-beta.2"), true), None);
        // The stable release outranks its betas.
        let with_stable = [
            releases[1].clone(),
            release("v0.3.0", "2026-12-20T10:00:00Z"),
        ];
        assert_eq!(
            choose(&with_stable, &build("0.3.0-beta.1"), true)
                .unwrap()
                .tag,
            "v0.3.0"
        );
    }

    #[test]
    fn only_the_summary_of_the_notes_is_shown() {
        let body = format!(
            "- Cursor mais suave.\n- Sair fecha tudo.\n\n{NOTES_MARKER}\n\n## Mudanças\n- feat: x"
        );
        assert_eq!(
            notes_summary(&body),
            "- Cursor mais suave.\n- Sair fecha tudo."
        );
        assert_eq!(notes_summary("no marker"), "no marker");
        assert_eq!(notes_summary(""), "");
        let long = "a".repeat(MAX_NOTES + 10);
        assert_eq!(notes_summary(&long).chars().count(), MAX_NOTES + 1);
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
        let releases = fetch_releases_from(&Source::github()).expect("GitHub answers");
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
        let github = Source::github();
        assert!(github.trusts(
            "https://github.com/gabriel-07a/lan-mouse-custom/releases/download/v0.2.23/x.exe"
        ));
        assert!(!github.trusts("https://github.com/someone/else/releases/download/v1/x.exe"));
        assert!(!github.trusts(
            "http://github.com/gabriel-07a/lan-mouse-custom/releases/download/v0.2.23/x.exe"
        ));
    }
}
