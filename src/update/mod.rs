//! Self-update. One check of the latest GitHub release at the start; after the user approves, a
//! download next to the exe, SHA-256 and minisign (Ed25519) verification, and an in-place
//! replacement of the running exe.

#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(windows)]
pub mod windows;

#[cfg(windows)]
const ASSET_SUFFIX: &str = "windows-x86_64.exe";
#[cfg(target_os = "linux")]
const ASSET_SUFFIX: &str = "linux-x86_64";

use std::{
    fmt,
    fs::File,
    io::{Read, Write},
    time::Duration,
};

#[cfg(any(windows, test))]
use std::{fs, path::Path};

use serde_json::Value;
use sha2::{Digest, Sha256};

/// The running version; the only version source.
pub const CURRENT: &str = env!("CARGO_PKG_VERSION");

/// The path of the running exe, also after an update renamed it. Use this instead of
/// `std::env::current_exe`.
#[cfg(windows)]
pub fn current_exe() -> std::io::Result<std::path::PathBuf> {
    std::env::current_exe().map(windows::renamed)
}

/// The owner's minisign public key, which signs `SHA256SUMS.txt`. Key ID 7BE88E1C79526D3F.
const RELEASE_PUBLIC_KEY: &str = "RWQ/bVJ5HI7oe6XkZR2U4UUv1tknoyayc5GSJPnbisxI0O+IyLmfXMFT";

const REPO: &str = "krsticlazar/KLeaner";
const MAX_EXE_SIZE: u64 = 64 << 20;
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    channel: Channel,
}

// Only the installed build can be a pre-release. Release tags must be stable.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Channel {
    Prerelease(&'static str),
    Stable,
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        if let Channel::Prerelease(suffix) = self.channel {
            write!(f, "-{suffix}")?;
        }
        Ok(())
    }
}

impl Version {
    /// Stable `MAJOR.MINOR.PATCH`, optional leading `v`; pre-release or build suffixes are rejected.
    pub fn parse(text: &str) -> Option<Self> {
        let mut parts = text.strip_prefix('v').unwrap_or(text).split('.');
        let mut number = || {
            let part = parts.next()?;
            // Digits only: `u64::parse` alone would accept a leading `+`.
            if !part.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            part.parse().ok()
        };
        let version = Self {
            major: number()?,
            minor: number()?,
            patch: number()?,
            channel: Channel::Stable,
        };
        parts.next().is_none().then_some(version)
    }

    pub fn current() -> Self {
        Self::installed(CURRENT)
    }

    fn installed(cargo_version: &'static str) -> Self {
        let version = cargo_version.split('+').next().unwrap();
        let (core, channel) = match version.split_once('-') {
            Some((core, suffix)) => (core, Channel::Prerelease(suffix)),
            None => (version, Channel::Stable),
        };
        Self {
            channel,
            ..Self::parse(core).expect("Cargo validates the version core")
        }
    }
}

/// A newer, validated release with every asset the update needs.
#[derive(Clone, Debug)]
pub struct Release {
    pub version: Version,
    /// GitHub release page, opened by "View release notes".
    pub page_url: String,
    /// Release filename for this platform.
    pub asset_name: String,
    pub asset_url: String,
    pub asset_size: u64,
    /// GitHub's `digest` field (`sha256:<hex>`), when present.
    pub asset_digest: Option<[u8; 32]>,
    pub sums_url: String,
    pub signature_url: String,
}

/// Steps the dialog shows while `install` runs.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Progress {
    Downloading { done: u64, total: u64 },
    Verifying,
    PreparingRestart,
    Updating,
}

/// Where to look and which key to trust. Release builds always get the production values.
struct Endpoints {
    api: String,
    base: String,
    key: String,
    https_only: bool,
}

fn endpoints() -> Endpoints {
    #[allow(unused_mut)]
    let mut endpoints = Endpoints {
        api: format!("https://api.github.com/repos/{REPO}/releases/latest"),
        base: format!("https://github.com/{REPO}"),
        key: RELEASE_PUBLIC_KEY.to_owned(),
        https_only: true,
    };
    // Test hooks for local end-to-end runs; compiled out of release builds.
    #[cfg(debug_assertions)]
    {
        if let Ok(server) = std::env::var("KLEANER_UPDATE_SERVER") {
            let server = server.trim_end_matches('/');
            endpoints.api = format!("{server}/repos/{REPO}/releases/latest");
            endpoints.base = format!("{server}/{REPO}");
            endpoints.https_only = false;
        }
        if let Ok(key) = std::env::var("KLEANER_UPDATE_KEY") {
            endpoints.key = key;
        }
    }
    endpoints
}

fn hex32(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0; 32];
    for (byte, pair) in out.iter_mut().zip(text.as_bytes().chunks(2)) {
        *byte = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
    }
    Some(out)
}

/// Validates the `releases/latest` JSON. `Ok(None)`: nothing to install (draft, pre-release,
/// not newer, or an asset is missing). `Err`: the release is malformed or points off `base`.
pub fn parse_release(json: &[u8], current: Version, base: &str) -> Result<Option<Release>, String> {
    let root: Value =
        serde_json::from_slice(json).map_err(|e| format!("The release data is not JSON: {e}"))?;
    let flag = |key: &str| root[key].as_bool().unwrap_or(false);
    if flag("draft") || flag("prerelease") {
        return Ok(None);
    }
    let tag = root["tag_name"]
        .as_str()
        .ok_or("The release has no tag name.")?;
    let Some(version) = Version::parse(tag) else {
        return Ok(None);
    };
    if version <= current {
        return Ok(None);
    }

    let asset_name = format!("kleaner-{version}-{ASSET_SUFFIX}");
    let sums_name = "SHA256SUMS.txt";
    let signature_name = "SHA256SUMS.txt.minisig";
    let assets = root["assets"].as_array().map_or(&[][..], Vec::as_slice);
    let find = |name: &str| assets.iter().find(|a| a["name"].as_str() == Some(name));
    let (Some(exe), Some(sums), Some(signature)) =
        (find(&asset_name), find(sums_name), find(signature_name))
    else {
        return Ok(None);
    };
    let url_of = |asset: &Value, name: &str| {
        let expected = format!("{base}/releases/download/{tag}/{name}");
        match asset["browser_download_url"].as_str() {
            Some(url) if url == expected => Ok(expected),
            _ => Err(format!(
                "The download address of {name} is not the project's release."
            )),
        }
    };
    let asset_url = url_of(exe, &asset_name)?;
    let sums_url = url_of(sums, sums_name)?;
    let signature_url = url_of(signature, signature_name)?;

    let page_url = format!("{base}/releases/tag/{tag}");
    if root["html_url"].as_str() != Some(&page_url) {
        return Err("The release page is not the project's release page.".to_owned());
    }
    let asset_size = exe["size"]
        .as_u64()
        .filter(|size| (1..=MAX_EXE_SIZE).contains(size))
        .ok_or("The release exe has an unusable size.")?;
    let asset_digest = match &exe["digest"] {
        Value::Null => None,
        digest => Some(
            digest
                .as_str()
                .and_then(|d| d.strip_prefix("sha256:"))
                .and_then(hex32)
                .ok_or("The release exe has an unreadable checksum.")?,
        ),
    };
    Ok(Some(Release {
        version,
        page_url,
        asset_name,
        asset_url,
        asset_size,
        asset_digest,
        sums_url,
        signature_url,
    }))
}

/// The SHA-256 listed for `name` in a `sha256sum` style file (`<hex>  <name>` or `<hex> *<name>`).
/// `None` when absent, unreadable, or listed twice with different hashes.
pub fn sums_entry(text: &str, name: &str) -> Option<[u8; 32]> {
    let mut found = None;
    for line in text.lines() {
        let Some((hash, rest)) = line.split_at_checked(64) else {
            continue;
        };
        let listed = rest.strip_prefix("  ").or_else(|| rest.strip_prefix(" *"));
        if listed != Some(name) {
            continue;
        }
        let hash = hex32(hash)?;
        if found.is_some_and(|previous| previous != hash) {
            return None;
        }
        found = Some(hash);
    }
    found
}

/// Checks the minisign `signature` text of `sums` against the base64 `public_key` line.
pub fn verify_signature(sums: &[u8], signature: &str, public_key: &str) -> Result<(), String> {
    let key = minisign_verify::PublicKey::from_base64(public_key.trim())
        .map_err(|e| format!("The update key is unusable: {e}"))?;
    let signature = minisign_verify::Signature::decode(signature)
        .map_err(|e| format!("The update signature is unreadable: {e}"))?;
    key.verify(sums, &signature, false)
        .map_err(|e| format!("The update signature is not valid: {e}"))
}

struct Http {
    connect: Duration,
    global: Duration,
    https_only: bool,
}

/// One GET; only HTTP 200 is Ok. The single place that builds an HTTP client.
fn open(
    url: &str,
    http: &Http,
    headers: &[(&str, &str)],
) -> Result<ureq::http::Response<ureq::Body>, String> {
    #[cfg(windows)]
    use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
    let config = ureq::Agent::config_builder();
    // Linux uses ureq's default rustls provider and bundled roots.
    #[cfg(windows)]
    let config = config.tls_config(
        TlsConfig::builder()
            .provider(TlsProvider::NativeTls)
            .root_certs(RootCerts::PlatformVerifier)
            .build(),
    );
    let agent: ureq::Agent = config
        .https_only(http.https_only)
        .http_status_as_error(false)
        .max_redirects(5)
        .timeout_connect(Some(http.connect))
        .timeout_global(Some(http.global))
        .build()
        .into();
    let mut request = agent
        .get(url)
        .header("User-Agent", format!("kleaner/{CURRENT}"));
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = request.call().map_err(|e| e.to_string())?;
    match response.status().as_u16() {
        200 => Ok(response),
        status => Err(format!("The server answered HTTP {status}.")),
    }
}

/// GET into memory, failing when the body is longer than `cap` bytes.
fn get_capped(
    url: &str,
    cap: u64,
    http: &Http,
    headers: &[(&str, &str)],
) -> Result<Vec<u8>, String> {
    let mut response = open(url, http, headers)?;
    let body = response.body_mut();
    body.with_config()
        .limit(cap)
        .read_to_vec()
        .map_err(|e| e.to_string())
}

/// For an archive, a deletion or a purge in this window: no update of this exe can run meanwhile.
#[cfg(windows)]
pub fn lock_job() -> Result<windows::Lock, String> {
    let exe = current_exe().map_err(|e| format!("KLeaner cannot find its own file: {e}"))?;
    windows::lock_job(&exe)
}

/// Blocking startup check. `None` when offline, up to date or rate limited, on any HTTP or metadata
/// error, or on a platform without release files.
pub fn check() -> Option<Release> {
    if !cfg!(target_arch = "x86_64") {
        return None;
    }
    check_at(&endpoints())
}

fn check_at(endpoints: &Endpoints) -> Option<Release> {
    let http = Http {
        connect: Duration::from_secs(5),
        global: Duration::from_secs(15),
        https_only: endpoints.https_only,
    };
    let headers = [
        ("Accept", "application/vnd.github+json"),
        ("X-GitHub-Api-Version", "2022-11-28"),
    ];
    let json = get_capped(&endpoints.api, 1 << 20, &http, &headers).ok()?;
    parse_release(&json, Version::current(), &endpoints.base)
        .ok()
        .flatten()
}

/// Blocking: download, verify, then replace this exe and restart. `Ok` means that the new version
/// runs and has confirmed its start, so this process must close its window now. Errors are readable
/// sentences for the dialog.
pub fn install(release: &Release, progress: &dyn Fn(Progress)) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        linux::install(linux::current_exe()?, &endpoints(), release, progress)
    }
    #[cfg(windows)]
    {
        let exe = current_exe().map_err(|e| format!("KLeaner cannot find its own file: {e}"))?;
        let _lock = windows::lock_update(&exe)?;
        let staging = windows::staging_path(&exe);
        download(&endpoints(), release, &staging, progress)?;
        windows::apply(&exe, &staging, progress).inspect_err(|_| {
            let _ = fs::remove_file(&staging);
        })
    }
}

/// Downloads and verifies the release exe into `staging`; on any failure `staging` is removed.
#[cfg(any(windows, test))]
fn download(
    endpoints: &Endpoints,
    release: &Release,
    staging: &Path,
    progress: &dyn Fn(Progress),
) -> Result<(), String> {
    let _ = fs::remove_file(staging);
    let mut file = File::create_new(staging).map_err(|e| match e.kind() {
        std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem => format!(
            "KLeaner cannot write to {}. Move KLeaner to a folder you can write to, or download the new version by hand.",
            staging.parent().unwrap_or(staging).display()
        ),
        _ => format!("KLeaner cannot create {}: {e}", staging.display()),
    })?;
    let result = fetch_verified(endpoints, release, &mut file, progress);
    drop(file);
    result.inspect_err(|_| {
        let _ = fs::remove_file(staging);
    })
}

fn fetch_verified(
    endpoints: &Endpoints,
    release: &Release,
    file: &mut File,
    progress: &dyn Fn(Progress),
) -> Result<(), String> {
    let http = Http {
        connect: Duration::from_secs(10),
        global: Duration::from_secs(600),
        https_only: endpoints.https_only,
    };
    let sums = get_capped(&release.sums_url, 64 << 10, &http, &[])
        .map_err(|e| format!("Could not download the checksum list: {e}"))?;
    let signature = get_capped(&release.signature_url, 16 << 10, &http, &[])
        .map_err(|e| format!("Could not download the signature: {e}"))?;
    let signature = String::from_utf8(signature)
        .map_err(|_| "The update signature is unreadable.".to_owned())?;
    verify_signature(&sums, &signature, &endpoints.key)?;
    let want = std::str::from_utf8(&sums)
        .ok()
        .and_then(|text| sums_entry(text, &release.asset_name))
        .ok_or("The signed checksum list has no usable entry for this version.")?;
    if release.asset_digest.is_some_and(|digest| digest != want) {
        return Err("GitHub's checksum for the download differs from the signed one.".to_owned());
    }

    let total = release.asset_size;
    let mut response = open(&release.asset_url, &http, &[])
        .map_err(|e| format!("Could not download the update: {e}"))?;
    // The limit stops a server that sends more than the release says it has.
    let mut body = response
        .body_mut()
        .with_config()
        .limit(release.asset_size)
        .reader();
    let mut hasher = Sha256::new();
    let mut buffer = [0; 16 << 10];
    let (mut done, mut reported) = (0u64, 0u64);
    progress(Progress::Downloading { done, total });
    loop {
        let n = body
            .read(&mut buffer)
            .map_err(|e| format!("The download failed: {e}"))?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
        file.write_all(&buffer[..n])
            .map_err(|e| format!("KLeaner cannot write the update to disk: {e}"))?;
        done += n as u64;
        if done - reported >= 64 << 10 {
            progress(Progress::Downloading { done, total });
            reported = done;
        }
    }
    if done != reported {
        progress(Progress::Downloading { done, total });
    }

    progress(Progress::Verifying);
    if done != release.asset_size {
        return Err("The download is incomplete.".to_owned());
    }
    if <[u8; 32]>::from(hasher.finalize()) != want {
        return Err("The download does not match its signed checksum.".to_owned());
    }
    file.flush()
        .and_then(|()| file.sync_all())
        .map_err(|e| format!("KLeaner cannot finish writing the update: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const BASE: &str = "https://github.com/krsticlazar/KLeaner";
    const FIXTURE_EXE: &str = "kleaner-0.2.0-windows-x86_64.exe";
    #[cfg(windows)]
    const EXE: &str = FIXTURE_EXE;
    #[cfg(target_os = "linux")]
    const EXE: &str = "kleaner-0.2.0-linux-x86_64";
    const SUMS: &str = include_str!("../../tests/fixtures/update/SHA256SUMS.txt");
    const SIGNATURE: &str = include_str!("../../tests/fixtures/update/SHA256SUMS.txt.minisig");
    const TEST_KEY: &str = include_str!("../../tests/fixtures/update/test.pub");
    const OTHER_KEY: &str = include_str!("../../tests/fixtures/update/other.pub");

    fn v(text: &str) -> Version {
        Version::parse(text).unwrap()
    }

    /// The base64 line of a minisign `.pub` file.
    fn key_line(pub_file: &str) -> &str {
        pub_file.lines().nth(1).unwrap()
    }

    fn release_json(base: &str, tag: &str) -> Value {
        let exe = format!("kleaner-{}-{ASSET_SUFFIX}", &tag[1..]);
        let url = |name: &str| format!("{base}/releases/download/{tag}/{name}");
        json!({
            "tag_name": tag,
            "draft": false,
            "prerelease": false,
            "html_url": format!("{base}/releases/tag/{tag}"),
            "assets": [
                {"name": exe, "size": 1000, "browser_download_url": url(&exe)},
                {"name": "SHA256SUMS.txt", "size": 200, "browser_download_url": url("SHA256SUMS.txt")},
                {"name": "SHA256SUMS.txt.minisig", "size": 300, "browser_download_url": url("SHA256SUMS.txt.minisig")},
            ],
        })
    }

    fn parse(value: &Value, current: &str) -> Result<Option<Release>, String> {
        parse_release(&serde_json::to_vec(value).unwrap(), v(current), BASE)
    }

    #[test]
    fn version_parse_and_order() {
        assert_eq!(v("0.1.3"), v("v0.1.3"));
        assert!(v("0.1.10") > v("0.1.9"));
        assert!(v("0.2.0") > v("0.1.99"));
        assert_eq!(v("1.2.3").to_string(), "1.2.3");
        for bad in [
            "",
            "v",
            "1",
            "1.2",
            "1.2.3.4",
            "1.2.x",
            "1.2.3-rc.1",
            "1.2.3+b5",
            "+1.2.3",
            "1.+2.3",
            "1..3",
            " 1.2.3",
            "1.2.3 ",
            "vv1.2.3",
            "1.2.-3",
            "99999999999999999999.0.0",
        ] {
            assert_eq!(Version::parse(bad), None, "{bad:?}");
        }
        assert_eq!(
            Version::current().to_string(),
            CURRENT.split('+').next().unwrap()
        );
    }

    #[test]
    fn stable_release_upgrades_its_release_candidate() {
        let rc = Version::installed("1.0.0-rc.1");
        assert_eq!(rc.to_string(), "1.0.0-rc.1");
        assert!(v("0.99.99") < rc && rc < v("1.0.0"));
        for (tag, offered) in [("v1.0.0", true), ("v1.0.0-rc.2", false)] {
            let json = serde_json::to_vec(&release_json(BASE, tag)).unwrap();
            assert_eq!(parse_release(&json, rc, BASE).unwrap().is_some(), offered);
        }
    }

    #[test]
    fn newer_release_is_accepted_including_direct_jumps() {
        let release = parse(&release_json(BASE, "v0.2.0"), "0.1.8")
            .unwrap()
            .unwrap();
        assert_eq!(release.version, v("0.2.0"));
        assert_eq!(release.asset_name, EXE);
        assert_eq!(release.asset_size, 1000);
        assert_eq!(release.asset_digest, None);
        assert_eq!(release.page_url, format!("{BASE}/releases/tag/v0.2.0"));
        assert!(release.asset_url.ends_with(&format!("/v0.2.0/{EXE}")));
        assert!(release.sums_url.ends_with("/v0.2.0/SHA256SUMS.txt"));
        assert!(
            release
                .signature_url
                .ends_with("/v0.2.0/SHA256SUMS.txt.minisig")
        );
        assert!(
            parse(&release_json(BASE, "v0.2.0"), "0.1.1")
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn nothing_to_do_cases_are_none() {
        let ok = release_json(BASE, "v0.2.0");
        for current in ["0.2.0", "0.2.1", "1.0.0"] {
            assert!(parse(&ok, current).unwrap().is_none(), "{current}");
        }
        for (key, value) in [("draft", json!(true)), ("prerelease", json!(true))] {
            let mut release = ok.clone();
            release[key] = value;
            assert!(parse(&release, "0.1.0").unwrap().is_none(), "{key}");
        }
        for tag in ["v0.2.0-rc.1", "nightly", "v0.2"] {
            let mut release = ok.clone();
            release["tag_name"] = json!(tag);
            assert!(parse(&release, "0.1.0").unwrap().is_none(), "{tag}");
        }
        for missing in [EXE, "SHA256SUMS.txt", "SHA256SUMS.txt.minisig"] {
            let mut release = ok.clone();
            release["assets"]
                .as_array_mut()
                .unwrap()
                .retain(|a| a["name"] != missing);
            assert!(parse(&release, "0.1.0").unwrap().is_none(), "{missing}");
        }
        // Only an exact asset name counts.
        let mut release = ok.clone();
        release["assets"][0]["name"] = json!(format!("{EXE}.zip"));
        assert!(parse(&release, "0.1.0").unwrap().is_none());
    }

    #[test]
    fn foreign_or_malformed_metadata_is_an_error() {
        let ok = release_json(BASE, "v0.2.0");
        let mut cases = Vec::new();
        for host in [
            "https://github.com.evil.example/krsticlazar/KLeaner",
            "https://github.com/other/KLeaner",
            "http://github.com/krsticlazar/KLeaner",
        ] {
            let mut release = ok.clone();
            release["assets"][1]["browser_download_url"] =
                json!(format!("{host}/releases/download/v0.2.0/SHA256SUMS.txt"));
            cases.push(("sums url", release));
            let mut release = ok.clone();
            release["html_url"] = json!(format!("{host}/releases/tag/v0.2.0"));
            cases.push(("page url", release));
        }
        let mut release = ok.clone();
        release["assets"][0]["browser_download_url"] =
            json!(format!("{BASE}/releases/download/v0.1.9/{EXE}"));
        cases.push(("wrong tag in path", release));
        let mut release = ok.clone();
        release["assets"][2]["browser_download_url"] = json!(null);
        cases.push(("no url", release));
        for size in [
            json!(0),
            json!(64 * 1024 * 1024 + 1),
            json!(-1),
            json!("5"),
            json!(null),
        ] {
            let mut release = ok.clone();
            release["assets"][0]["size"] = size;
            cases.push(("size", release));
        }
        for digest in [
            json!("sha256:abc"),
            json!("sha1:".to_owned() + &"a".repeat(64)),
            json!("sha256:".to_owned() + &"g".repeat(64)),
            json!("sha256:+".to_owned() + &"a".repeat(63)),
            json!(7),
        ] {
            let mut release = ok.clone();
            release["assets"][0]["digest"] = digest;
            cases.push(("digest", release));
        }
        for (what, release) in cases {
            assert!(parse(&release, "0.1.0").is_err(), "{what}: {release}");
        }
        assert!(parse_release(b"not json", v("0.1.0"), BASE).is_err());
        assert!(parse(&json!({"draft": false}), "0.1.0").is_err());
    }

    #[test]
    fn size_limits_and_digest() {
        let mut release = release_json(BASE, "v0.2.0");
        release["assets"][0]["size"] = json!(64 * 1024 * 1024);
        release["assets"][0]["digest"] = json!("sha256:".to_owned() + &"Ab".repeat(32));
        let release = parse(&release, "0.1.0").unwrap().unwrap();
        assert_eq!(release.asset_size, 64 << 20);
        assert_eq!(release.asset_digest, Some([0xab; 32]));
    }

    #[test]
    fn sums_entry_formats() {
        let hash = "ab".repeat(32);
        let want = Some([0xab; 32]);
        for text in [
            format!("{hash}  {EXE}\n"),
            format!("{hash} *{EXE}\n"),
            format!("{hash}  {EXE}\r\n"),
            format!("{hash} *other\r\n{hash} *{EXE}"),
            format!("{hash}  {EXE}\n{hash} *{EXE}\n"),
        ] {
            assert_eq!(sums_entry(&text, EXE), want, "{text:?}");
        }
        let other = "cd".repeat(32);
        for text in [
            format!("{hash}  {EXE}.zip\n"),
            format!("{hash}  x{EXE}\n"),
            format!("{hash}   {EXE}\n"),
            format!("{hash} {EXE}\n"),
            format!("{hash}\t{EXE}\n"),
            format!("{}  {EXE}\n", &hash[2..]),
            format!("{}  {EXE}\n", "zz".repeat(32)),
            format!("{hash}  {EXE}\n{other}  {EXE}\n"),
            String::new(),
        ] {
            assert_eq!(sums_entry(&text, EXE), None, "{text:?}");
        }
        assert_eq!(sums_entry(SUMS, FIXTURE_EXE).map(|h| h[0]), Some(0x68));
    }

    #[test]
    fn signature_checks() {
        let key = key_line(TEST_KEY);
        assert_eq!(verify_signature(SUMS.as_bytes(), SIGNATURE, key), Ok(()));
        // Whitespace around the key line is tolerated.
        assert!(verify_signature(SUMS.as_bytes(), SIGNATURE, &format!(" {key}\n")).is_ok());

        let tampered = SUMS.replacen('6', "7", 1);
        assert!(verify_signature(tampered.as_bytes(), SIGNATURE, key).is_err());
        assert!(verify_signature(SUMS.as_bytes(), SIGNATURE, key_line(OTHER_KEY)).is_err());
        assert!(verify_signature(SUMS.as_bytes(), "garbage", key).is_err());
        assert!(verify_signature(SUMS.as_bytes(), SIGNATURE, "").is_err());
        assert!(verify_signature(SUMS.as_bytes(), SIGNATURE, "not a key").is_err());
    }

    #[test]
    fn release_builds_default_to_https_production() {
        // KLEANER_UPDATE_* are not set by the test run, so this is the production configuration.
        if std::env::var_os("KLEANER_UPDATE_SERVER").is_none() {
            let endpoints = endpoints();
            assert_eq!(
                endpoints.api,
                "https://api.github.com/repos/krsticlazar/KLeaner/releases/latest"
            );
            assert_eq!(endpoints.base, BASE);
            assert!(endpoints.https_only);
            assert!(minisign_verify::PublicKey::from_base64(&endpoints.key).is_ok());
        }
    }

    mod http {
        use super::*;
        use std::{
            cell::RefCell,
            io::{Read, Write},
            net::TcpListener,
            sync::{Arc, Mutex},
            thread,
            time::Instant,
        };

        const PAYLOAD: &[u8] = include_bytes!("../../tests/fixtures/update/payload.bin");

        fn response(status: &str, headers: &str, body: &[u8]) -> Vec<u8> {
            let mut out = format!(
                "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .into_bytes();
            out.extend_from_slice(body);
            out
        }

        /// Serves `answer(origin, request path)` on 127.0.0.1 and records every request head.
        fn serve(
            answer: impl Fn(&str, &str) -> Vec<u8> + Send + 'static,
        ) -> (String, Arc<Mutex<Vec<String>>>) {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let origin = format!("http://{}", listener.local_addr().unwrap());
            let requests = Arc::new(Mutex::new(Vec::new()));
            let (log, own_origin) = (requests.clone(), origin.clone());
            thread::spawn(move || {
                for mut stream in listener.incoming().flatten() {
                    let mut head = Vec::new();
                    let mut byte = [0];
                    while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
                        head.push(byte[0]);
                    }
                    let head = String::from_utf8_lossy(&head).into_owned();
                    let path = head.split(' ').nth(1).unwrap_or("").to_owned();
                    log.lock().unwrap().push(head);
                    let _ = stream.write_all(&answer(&own_origin, &path));
                }
            });
            (origin, requests)
        }

        fn http(global: Duration) -> Http {
            Http {
                connect: Duration::from_secs(2),
                global,
                https_only: false,
            }
        }

        fn endpoints_at(origin: &str, key: &str) -> Endpoints {
            Endpoints {
                api: format!("{origin}/repos/krsticlazar/KLeaner/releases/latest"),
                base: format!("{origin}/krsticlazar/KLeaner"),
                key: key.to_owned(),
                https_only: false,
            }
        }

        fn latest(origin: &str, _path: &str) -> Vec<u8> {
            let base = format!("{origin}/krsticlazar/KLeaner");
            let body = serde_json::to_vec(&release_json(&base, "v99.0.0")).unwrap();
            response("200 OK", "Content-Type: application/json\r\n", &body)
        }

        #[test]
        fn check_reads_the_latest_release() {
            let (origin, requests) = serve(latest);
            let release = check_at(&endpoints_at(&origin, "key")).unwrap();
            assert_eq!(release.version, v("99.0.0"));
            assert_eq!(release.asset_name, format!("kleaner-99.0.0-{ASSET_SUFFIX}"));
            let requests = requests.lock().unwrap();
            assert_eq!(requests.len(), 1);
            let head = &requests[0];
            assert!(head.starts_with("GET /repos/krsticlazar/KLeaner/releases/latest "));
            let header = |name: &str| {
                head.lines().find_map(|line| {
                    let (key, value) = line.split_once(": ")?;
                    key.eq_ignore_ascii_case(name).then_some(value)
                })
            };
            assert_eq!(header("User-Agent").unwrap(), format!("kleaner/{CURRENT}"));
            assert_eq!(header("Accept"), Some("application/vnd.github+json"));
            assert_eq!(header("X-GitHub-Api-Version"), Some("2022-11-28"));
        }

        #[test]
        fn check_is_none_on_errors() {
            for canned in [
                response("403 Forbidden", "x-ratelimit-remaining: 0\r\n", b"{}"),
                response("429 Too Many Requests", "", b"{}"),
                response("404 Not Found", "", b"{}"),
                response("500 Internal Server Error", "", b"oops"),
                response("200 OK", "", b"not json"),
                response("200 OK", "", &vec![b' '; (1 << 20) + 1]),
                Vec::new(),
            ] {
                let (origin, requests) = serve(move |_, _| canned.clone());
                assert!(check_at(&endpoints_at(&origin, "key")).is_none());
                assert_eq!(requests.lock().unwrap().len(), 1, "no retry");
            }
            // Offline: nothing listens there.
            let port = TcpListener::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap();
            assert!(check_at(&endpoints_at(&format!("http://{port}"), "key")).is_none());
        }

        #[test]
        fn get_capped_limits_size_and_time() {
            let (origin, _) = serve(|_, _| response("200 OK", "", &[7; 100]));
            let url = format!("{origin}/x");
            let long = http(Duration::from_secs(10));
            assert_eq!(get_capped(&url, 100, &long, &[]).unwrap().len(), 100);
            assert!(get_capped(&url, 99, &long, &[]).is_err());

            // Accepts but never answers: the global timeout must end the request.
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/x", listener.local_addr().unwrap());
            let held = thread::spawn(move || {
                let stream = listener.accept().unwrap();
                thread::sleep(Duration::from_secs(4));
                drop(stream);
            });
            let start = Instant::now();
            assert!(get_capped(&url, 100, &http(Duration::from_secs(1)), &[]).is_err());
            assert!(
                start.elapsed() < Duration::from_secs(3),
                "{:?}",
                start.elapsed()
            );
            held.join().unwrap();
        }

        #[cfg(target_os = "linux")]
        mod linux_install {
            use super::*;
            use std::os::unix::fs::{MetadataExt, PermissionsExt};

            const PROGRAM: &[u8] = include_bytes!("../../tests/fixtures/update/linux/payload.sh");
            const LIST: &[u8] = include_bytes!("../../tests/fixtures/update/linux/SHA256SUMS.txt");
            const SIG: &[u8] =
                include_bytes!("../../tests/fixtures/update/linux/SHA256SUMS.txt.minisig");
            const KEY: &str = include_str!("../../tests/fixtures/update/linux/test.pub");

            fn server() -> Endpoints {
                let (origin, _) = serve(|origin, path| {
                    let body: &[u8] = match path.rsplit('/').next().unwrap() {
                        "latest" => {
                            let mut release = release_json(&format!("{origin}/{REPO}"), "v99.0.0");
                            release["assets"][0]["size"] = json!(PROGRAM.len());
                            return response("200 OK", "", &serde_json::to_vec(&release).unwrap());
                        }
                        "SHA256SUMS.txt" => LIST,
                        "SHA256SUMS.txt.minisig" => SIG,
                        "kleaner-99.0.0-linux-x86_64" => PROGRAM,
                        _ => return response("404 Not Found", "", b""),
                    };
                    response("200 OK", "", body)
                });
                endpoints_at(&origin, key_line(KEY))
            }

            #[test]
            fn signed_restart_and_rollback() {
                let endpoints = server();
                let release = check_at(&endpoints).unwrap();
                for fail in [false, true] {
                    let dir = tempfile::tempdir().unwrap();
                    let exe = dir.path().join("kleaner");
                    fs::write(&exe, b"old").unwrap();
                    let original = exe.metadata().unwrap().ino();
                    if fail {
                        fs::write(exe.with_extension("fail"), []).unwrap();
                    }
                    let result = linux::install(&exe, &endpoints, &release, &|_| {});
                    if fail {
                        assert!(result.unwrap_err().contains("restored"));
                        assert_eq!(exe.metadata().unwrap().ino(), original);
                        assert_eq!(fs::read(&exe).unwrap(), b"old");
                    } else {
                        result.unwrap();
                        assert_eq!(fs::read(&exe).unwrap(), PROGRAM);
                        assert_ne!(exe.metadata().unwrap().mode() & 0o100, 0);
                    }
                    assert!(!exe.with_extension("update-old").exists());
                }
            }

            #[test]
            fn retry_in_running_copy() {
                // Replace only a disposable copy of the test harness.
                let launch = std::env::current_exe().unwrap();
                if std::env::var_os("KLEANER_TEST_UPDATE_COPY").as_deref()
                    != Some(launch.as_os_str())
                {
                    let dir = tempfile::tempdir().unwrap();
                    let copy = dir.path().join("kleaner-retry-test");
                    fs::copy(&launch, &copy).unwrap();
                    let status = std::process::Command::new(&copy)
                        .env("KLEANER_TEST_UPDATE_COPY", &copy)
                        .args([
                            "--exact",
                            "update::tests::http::linux_install::retry_in_running_copy",
                        ])
                        .status()
                        .unwrap();
                    assert!(status.success());
                    assert_eq!(fs::read(copy).unwrap(), PROGRAM);
                    return;
                }
                assert_eq!(launch.file_name().unwrap(), "kleaner-retry-test");
                linux::remember_exe();
                let endpoints = server();
                let release = check_at(&endpoints).unwrap();
                let fail = launch.with_extension("fail");
                fs::write(&fail, []).unwrap();
                let error =
                    linux::install(linux::current_exe().unwrap(), &endpoints, &release, &|_| {})
                        .unwrap_err();
                assert!(error.contains("restored"));
                assert_ne!(std::env::current_exe().unwrap(), launch);
                fs::remove_file(fail).unwrap();

                // Simulate an interrupted update, then retry from this same process.
                let old = launch.with_extension("update-old");
                let partial = launch.with_extension("update-new-abc123ABC456");
                let unrelated = launch.with_extension("update-new-notes");
                fs::write(&old, b"backup").unwrap();
                fs::write(&partial, b"incomplete").unwrap();
                fs::write(&unrelated, b"notes").unwrap();
                linux::install(
                    linux::current_exe().unwrap(),
                    &endpoints,
                    &release,
                    &|step| {
                        if step == Progress::Updating {
                            // A second attempt must leave both the backup and active staging file alone.
                            let err = linux::install(&launch, &endpoints, &release, &|_| panic!())
                                .unwrap_err();
                            assert!(err.contains("lock"));
                            assert_eq!(
                                old.metadata().unwrap().ino(),
                                launch.metadata().unwrap().ino()
                            );
                        }
                    },
                )
                .unwrap();
                assert!(!partial.exists());
                assert!(!old.exists());
                assert_eq!(fs::read(unrelated).unwrap(), b"notes");
            }

            #[test]
            fn stale_window_preserves_unconfirmed_backup() {
                let dir = tempfile::tempdir().unwrap();
                let exe = dir.path().join("kleaner");
                let old = exe.with_extension("update-old");
                fs::write(&exe, b"unconfirmed").unwrap();
                fs::write(&old, b"backup").unwrap();
                let endpoints = server();
                let release = check_at(&endpoints).unwrap();
                assert!(linux::install(&exe, &endpoints, &release, &|_| panic!()).is_err());
                assert_eq!(fs::read(old).unwrap(), b"backup");
                assert_eq!(fs::read(exe).unwrap(), b"unconfirmed");
            }

            #[test]
            fn unwritable_folder_leaves_program_alone() {
                let endpoints = server();
                let release = check_at(&endpoints).unwrap();
                let dir = tempfile::tempdir().unwrap();
                let exe = dir.path().join("kleaner");
                fs::write(&exe, b"old").unwrap();
                fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o555)).unwrap();
                // Root can still write to a read-only directory.
                if !rustix::process::geteuid().is_root() {
                    let error =
                        linux::install(&exe, &endpoints, &release, &|_| panic!()).unwrap_err();
                    assert!(error.contains("cannot write"));
                    assert_eq!(fs::read(&exe).unwrap(), b"old");
                    assert_eq!(dir.path().read_dir().unwrap().count(), 1);
                }
                fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
            }
        }

        fn download_case(
            exe: Vec<u8>,
            key: &str,
            size: u64,
            digest: Option<[u8; 32]>,
        ) -> (Result<(), String>, Vec<Progress>, bool) {
            let (origin, _) = serve(move |_, path| match path {
                "/sums" => response("200 OK", "", SUMS.as_bytes()),
                "/sig" => response("200 OK", "", SIGNATURE.as_bytes()),
                "/exe" => response("200 OK", "", &exe),
                _ => response("404 Not Found", "", b""),
            });
            let release = Release {
                version: v("0.2.0"),
                page_url: String::new(),
                asset_name: FIXTURE_EXE.to_owned(),
                asset_url: format!("{origin}/exe"),
                asset_size: size,
                asset_digest: digest,
                sums_url: format!("{origin}/sums"),
                signature_url: format!("{origin}/sig"),
            };
            // Per server port, because tests that share a folder race to create and remove it.
            let port = origin.rsplit(':').next().unwrap();
            let dir = std::env::temp_dir()
                .join(format!("kleaner-update-test-{}-{port}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            let staging = dir.join("kleaner.exe.update-new");
            fs::write(&staging, b"leftover").unwrap();
            let steps = RefCell::new(Vec::new());
            let result = download(&endpoints_at(&origin, key), &release, &staging, &|p| {
                steps.borrow_mut().push(p)
            });
            let kept = staging.exists();
            if kept {
                assert_eq!(fs::read(&staging).unwrap(), PAYLOAD);
                fs::remove_file(&staging).unwrap();
            }
            let _ = fs::remove_dir(&dir);
            (result, steps.into_inner(), kept)
        }

        #[test]
        fn download_verifies_and_stages() {
            let key = key_line(TEST_KEY);
            let size = PAYLOAD.len() as u64;
            let digest = sums_entry(SUMS, FIXTURE_EXE);
            let (result, steps, kept) = download_case(PAYLOAD.to_vec(), key, size, digest);
            assert_eq!(result, Ok(()));
            assert!(kept);
            let total = size;
            assert_eq!(
                steps,
                [
                    Progress::Downloading { done: 0, total },
                    Progress::Downloading { done: size, total },
                    Progress::Verifying,
                ]
            );
        }

        #[test]
        fn download_failures_leave_no_staging_file() {
            let key = key_line(TEST_KEY);
            let size = PAYLOAD.len() as u64;
            let mut tampered = PAYLOAD.to_vec();
            tampered[0] ^= 1;
            let cases = [
                ("wrong content", tampered, key, size, None),
                ("too long", [PAYLOAD, b"x"].concat(), key, size, None),
                ("too short", PAYLOAD[1..].to_vec(), key, size, None),
                (
                    "wrong key",
                    PAYLOAD.to_vec(),
                    key_line(OTHER_KEY),
                    size,
                    None,
                ),
                (
                    "github digest differs",
                    PAYLOAD.to_vec(),
                    key,
                    size,
                    Some([1; 32]),
                ),
            ];
            for (what, exe, key, size, digest) in cases {
                let (result, steps, kept) = download_case(exe, key, size, digest);
                assert!(result.is_err(), "{what}");
                assert!(!kept, "{what}");
                assert!(!steps.contains(&Progress::PreparingRestart), "{what}");
            }
        }
    }
}
