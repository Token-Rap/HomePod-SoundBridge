use std::cmp::Ordering;
use std::ffi::c_void;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use uuid::Uuid;
use windows_sys::Win32::Networking::WinHttp::{
    INTERNET_DEFAULT_HTTPS_PORT, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
    WINHTTP_ACCESS_TYPE_DEFAULT_PROXY, WINHTTP_ADDREQ_FLAG_ADD, WINHTTP_ADDREQ_FLAG_REPLACE,
    WINHTTP_DISABLE_REDIRECTS, WINHTTP_FLAG_SECURE, WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_2,
    WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_3, WINHTTP_OPTION_DISABLE_FEATURE,
    WINHTTP_OPTION_SECURE_PROTOCOLS, WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_LOCATION,
    WINHTTP_QUERY_STATUS_CODE, WinHttpAddRequestHeaders, WinHttpCloseHandle, WinHttpConnect,
    WinHttpOpen, WinHttpOpenRequest, WinHttpQueryDataAvailable, WinHttpQueryHeaders,
    WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetOption,
    WinHttpSetTimeouts,
};
use windows_sys::Win32::Storage::FileSystem::{
    MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
};
use windows_sys::w;

pub const LATEST_RELEASE_URL: &str =
    "https://api.github.com/repos/Token-Rap/HomePod-SoundBridge/releases/latest";
pub const RELEASES_PAGE_URL: &str = "https://github.com/Token-Rap/HomePod-SoundBridge/releases";
const REPO_RELEASE_PREFIX: &str = "https://github.com/Token-Rap/HomePod-SoundBridge/";
pub const EXPECTED_ZIP_ASSET: &str = "HomePod-SoundBridge-windows-x64.zip";
pub const EXPECTED_SHA256_ASSET: &str = "HomePod-SoundBridge-windows-x64.zip.sha256";
const USER_AGENT: &str = concat!(
    "HomePod-SoundBridge/",
    env!("CARGO_PKG_VERSION"),
    " (+https://github.com/Token-Rap/HomePod-SoundBridge)"
);

pub const STARTUP_CHECK_DELAY: Duration = Duration::from_secs(12);
pub const CHECK_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);

const API_TIMEOUT_MS: i32 = 10_000;
const DOWNLOAD_CONNECT_TIMEOUT_MS: i32 = 10_000;
const DOWNLOAD_RECEIVE_TIMEOUT_MS: i32 = 30_000;
const MAX_REDIRECTS: usize = 5;
const MAX_API_BYTES: usize = 512 * 1024;
const MAX_SHA256_BYTES: usize = 4096;
const MAX_ZIP_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
enum PreIdentifier {
    Numeric(u64),
    AlphaNumeric(String),
}

impl Ord for PreIdentifier {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Numeric(a), Self::Numeric(b)) => a.cmp(b),
            (Self::Numeric(_), Self::AlphaNumeric(_)) => Ordering::Less,
            (Self::AlphaNumeric(_), Self::Numeric(_)) => Ordering::Greater,
            (Self::AlphaNumeric(a), Self::AlphaNumeric(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for PreIdentifier {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for PreIdentifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Numeric(value) => write!(f, "{value}"),
            Self::AlphaNumeric(value) => f.write_str(value),
        }
    }
}

#[derive(Clone, Debug)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pre: Vec<PreIdentifier>,
    build: Option<String>,
}

impl SemVer {
    pub fn current() -> Self {
        Self::parse(env!("CARGO_PKG_VERSION"))
            .expect("CARGO_PKG_VERSION must be a valid SemVer string")
    }

    pub fn parse(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        let without_v = trimmed
            .strip_prefix('v')
            .or_else(|| trimmed.strip_prefix('V'))
            .unwrap_or(trimmed);
        ensure!(!without_v.is_empty(), "empty version string");

        let (without_build, build) = match without_v.split_once('+') {
            Some((rest, metadata)) => {
                validate_build_metadata(metadata)?;
                (rest, Some(metadata.to_string()))
            }
            None => (without_v, None),
        };

        let (core, pre_raw) = match without_build.split_once('-') {
            Some((core, pre)) => (core, Some(pre)),
            None => (without_build, None),
        };

        let mut parts = core.split('.');
        let major = parse_numeric_part(parts.next().context("missing major version")?)?;
        let minor = parse_numeric_part(parts.next().context("missing minor version")?)?;
        let patch = parse_numeric_part(parts.next().context("missing patch version")?)?;
        ensure!(parts.next().is_none(), "unexpected extra version segment");

        let pre = match pre_raw {
            Some(pre_str) => parse_prerelease(pre_str)?,
            None => Vec::new(),
        };

        Ok(Self {
            major,
            minor,
            patch,
            pre,
            build,
        })
    }

    pub fn is_prerelease(&self) -> bool {
        !self.pre.is_empty()
    }

    pub fn tag(&self) -> String {
        format!("v{self}")
    }
}

impl PartialEq for SemVer {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for SemVer {}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => self.pre.cmp(&other.pre),
            })
    }
}

impl fmt::Display for SemVer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        if !self.pre.is_empty() {
            f.write_str("-")?;
            for (index, part) in self.pre.iter().enumerate() {
                if index > 0 {
                    f.write_str(".")?;
                }
                write!(f, "{part}")?;
            }
        }
        if let Some(build) = &self.build {
            write!(f, "+{build}")?;
        }
        Ok(())
    }
}

fn parse_numeric_part(part: &str) -> Result<u64> {
    ensure!(
        !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()),
        "invalid numeric version component {part:?}"
    );
    ensure!(
        part.len() == 1 || !part.starts_with('0'),
        "leading zero in numeric version component {part:?}"
    );
    part.parse()
        .with_context(|| format!("overflow in version component {part:?}"))
}

fn parse_prerelease(raw: &str) -> Result<Vec<PreIdentifier>> {
    ensure!(!raw.is_empty(), "empty prerelease identifier");
    let mut ids = Vec::new();
    for segment in raw.split('.') {
        ensure!(!segment.is_empty(), "empty prerelease segment");
        ensure!(
            segment
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-'),
            "invalid character in prerelease segment {segment:?}"
        );
        if segment.bytes().all(|b| b.is_ascii_digit()) {
            ids.push(PreIdentifier::Numeric(parse_numeric_part(segment)?));
        } else {
            ids.push(PreIdentifier::AlphaNumeric(segment.to_string()));
        }
    }
    Ok(ids)
}

fn validate_build_metadata(raw: &str) -> Result<()> {
    ensure!(!raw.is_empty(), "empty build metadata");
    for segment in raw.split('.') {
        ensure!(!segment.is_empty(), "empty build metadata segment");
        ensure!(
            segment
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-'),
            "invalid character in build metadata {segment:?}"
        );
    }
    Ok(())
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReleaseAssets {
    pub zip_name: String,
    pub zip_url: String,
    pub zip_size: u64,
    pub sha256_url: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReleaseInfo {
    pub version: SemVer,
    pub tag: String,
    pub title: String,
    pub html_url: String,
    pub published_at: Option<String>,
    pub assets: Option<ReleaseAssets>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CheckOutcome {
    UpToDate {
        current: SemVer,
        latest: Option<SemVer>,
    },
    UpdateAvailable(ReleaseInfo),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VerifiedDownload {
    pub version: SemVer,
    pub zip_path: PathBuf,
    pub sha256: String,
}

#[derive(Debug, Deserialize)]
struct GithubReleasePayload {
    tag_name: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    published_at: Option<String>,
    #[serde(default)]
    assets: Vec<GithubAssetPayload>,
}

#[derive(Debug, Deserialize)]
struct GithubAssetPayload {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: u64,
}

pub fn parse_github_release(payload: &[u8], current: &SemVer) -> Result<CheckOutcome> {
    let release: GithubReleasePayload =
        serde_json::from_slice(payload).context("parse GitHub release JSON")?;
    if release.draft || release.prerelease {
        return Ok(CheckOutcome::UpToDate {
            current: current.clone(),
            latest: None,
        });
    }
    let version = SemVer::parse(&release.tag_name)
        .with_context(|| format!("parse release tag {:?}", release.tag_name))?;
    if version.is_prerelease() {
        return Ok(CheckOutcome::UpToDate {
            current: current.clone(),
            latest: None,
        });
    }
    if version <= *current {
        return Ok(CheckOutcome::UpToDate {
            current: current.clone(),
            latest: Some(version),
        });
    }

    let html_url = if is_trusted_release_page_url(&release.html_url) {
        release.html_url
    } else {
        RELEASES_PAGE_URL.to_string()
    };
    let zip = release
        .assets
        .iter()
        .find(|asset| asset.name == EXPECTED_ZIP_ASSET)
        .filter(|asset| {
            is_trusted_github_asset_url(&asset.browser_download_url) && asset.size <= MAX_ZIP_BYTES
        });
    let sha = release
        .assets
        .iter()
        .find(|asset| asset.name == EXPECTED_SHA256_ASSET)
        .filter(|asset| is_trusted_github_asset_url(&asset.browser_download_url));
    let assets = match (zip, sha) {
        (Some(zip), Some(sha)) => Some(ReleaseAssets {
            zip_name: zip.name.clone(),
            zip_url: zip.browser_download_url.clone(),
            zip_size: zip.size,
            sha256_url: sha.browser_download_url.clone(),
        }),
        _ => None,
    };

    let title = sanitize_single_line(&release.name);
    let tag = version.tag();
    Ok(CheckOutcome::UpdateAvailable(ReleaseInfo {
        title: if title.is_empty() { tag.clone() } else { title },
        version,
        tag,
        html_url,
        published_at: release
            .published_at
            .map(|value| sanitize_single_line(&value)),
        assets,
    }))
}

fn sanitize_single_line(text: &str) -> String {
    text.chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect::<String>()
        .trim()
        .chars()
        .take(160)
        .collect()
}

pub fn is_trusted_release_page_url(url: &str) -> bool {
    !url.chars().any(char::is_control)
        && !url.contains('@')
        && url.starts_with(REPO_RELEASE_PREFIX)
        && parse_https_url(url).is_ok_and(|parsed| parsed.host == "github.com")
}

pub fn is_trusted_github_asset_url(url: &str) -> bool {
    parse_https_url(url).is_ok_and(|parsed| is_trusted_host(&parsed.host))
}

#[derive(Debug, Eq, PartialEq)]
pub struct HttpsUrl {
    pub host: String,
    pub port: u16,
    pub path: String,
}

pub fn parse_https_url(url: &str) -> Result<HttpsUrl> {
    ensure!(
        !url.chars().any(char::is_control),
        "URL contains control characters"
    );
    let rest = url
        .strip_prefix("https://")
        .context("update requests require HTTPS")?;
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    ensure!(
        !authority.is_empty() && !authority.contains('@'),
        "invalid HTTPS authority"
    );
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) if !h.contains(']') => {
            let port: u16 = p.parse().context("invalid HTTPS port")?;
            ensure!(port != 0, "invalid HTTPS port 0");
            (h, port)
        }
        _ => (authority, INTERNET_DEFAULT_HTTPS_PORT),
    };
    let host_lower = host.to_ascii_lowercase();
    ensure!(
        !host_lower.is_empty()
            && host_lower
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
            && !host_lower.starts_with('.')
            && !host_lower.ends_with('.')
            && !host_lower.contains(".."),
        "invalid HTTPS host"
    );
    Ok(HttpsUrl {
        host: host_lower,
        port,
        path: path.to_string(),
    })
}

fn is_trusted_host(host: &str) -> bool {
    host == "api.github.com" || host == "github.com" || host.ends_with(".githubusercontent.com")
}

pub fn parse_sha256_manifest(contents: &str, expected_filename: &str) -> Result<String> {
    let lines: Vec<&str> = contents
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    ensure!(!lines.is_empty(), "empty SHA-256 checksum manifest");

    let mut bare_hash: Option<String> = None;
    for line in &lines {
        let mut parts = line.split_whitespace();
        let hash_raw = parts.next().context("missing checksum hex")?;
        let Some(hash) = normalize_sha256_hex(hash_raw) else {
            continue;
        };
        if let Some(rest) = line.strip_prefix(hash_raw).map(str::trim)
            && !rest.is_empty()
        {
            let filename = rest.trim_start_matches('*');
            let leaf = filename.rsplit(['/', '\\']).next().unwrap_or(filename);
            if leaf == expected_filename {
                return Ok(hash);
            }
        } else if lines.len() == 1 {
            bare_hash = Some(hash);
        }
    }

    bare_hash.with_context(|| {
        format!("SHA-256 manifest did not contain a valid digest for {expected_filename}")
    })
}

fn normalize_sha256_hex(value: &str) -> Option<String> {
    if value.len() != 64 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(value.to_ascii_lowercase())
}

#[cfg(test)]
pub fn verify_sha256_bytes(bytes: &[u8], expected_hex: &str) -> Result<String> {
    let expected =
        normalize_sha256_hex(expected_hex.trim()).context("invalid expected SHA-256 hex")?;
    let actual = hex::encode(Sha256::digest(bytes));
    ensure!(
        bool::from(actual.as_bytes().ct_eq(expected.as_bytes())),
        "SHA-256 verification failed: expected {expected}, got {actual}"
    );
    Ok(actual)
}

pub fn verify_sha256_file(path: &Path, expected_hex: &str) -> Result<String> {
    let expected =
        normalize_sha256_hex(expected_hex.trim()).context("invalid expected SHA-256 hex")?;
    let mut file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    let actual = hex::encode(hasher.finalize());
    ensure!(
        bool::from(actual.as_bytes().ct_eq(expected.as_bytes())),
        "SHA-256 verification failed: expected {expected}, got {actual}"
    );
    Ok(actual)
}

pub fn fetch_latest_release(current: &SemVer) -> Result<CheckOutcome> {
    let headers = [
        "Accept: application/vnd.github+json",
        "X-GitHub-Api-Version: 2022-11-28",
    ];
    let body = http_get_bytes(LATEST_RELEASE_URL, &headers, MAX_API_BYTES, API_TIMEOUT_MS)?;
    parse_github_release(&body, current)
}

pub fn atomic_replace_file(source: &Path, destination: &Path) -> Result<()> {
    let src_w: Vec<u16> = source.as_os_str().encode_wide().chain([0]).collect();
    let dst_w: Vec<u16> = destination.as_os_str().encode_wide().chain([0]).collect();
    let ok = unsafe {
        MoveFileExW(
            src_w.as_ptr(),
            dst_w.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error()).with_context(|| {
            format!(
                "atomically replace {} with {}",
                destination.display(),
                source.display()
            )
        });
    }
    Ok(())
}

pub fn cleanup_stale_parts(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) == Some("part") {
            let _ = fs::remove_file(&path);
        }
    }
}

pub fn download_verified_release_cancellable(
    root: &Path,
    release: &ReleaseInfo,
    cancel: &AtomicBool,
) -> Result<VerifiedDownload> {
    let assets = release
        .assets
        .as_ref()
        .context("release does not include verified Windows x64 ZIP and SHA-256 assets")?;

    ensure!(
        !cancel.load(AtomicOrdering::Relaxed),
        "update download cancelled"
    );
    let sha_bytes = http_get_bytes(&assets.sha256_url, &[], MAX_SHA256_BYTES, API_TIMEOUT_MS)
        .context("download SHA-256 checksum file")?;
    let sha_text =
        std::str::from_utf8(&sha_bytes).context("SHA-256 checksum asset is not valid UTF-8")?;
    let expected_hash = parse_sha256_manifest(sha_text, &assets.zip_name)?;

    let target_dir = root.join("updates").join(&release.tag);
    fs::create_dir_all(&target_dir)
        .with_context(|| format!("create update directory {}", target_dir.display()))?;
    cleanup_stale_parts(&target_dir);
    let final_zip = target_dir.join(&assets.zip_name);
    let final_sha = target_dir.join(EXPECTED_SHA256_ASSET);
    let temp_zip = target_dir.join(format!("{}.{}.part", assets.zip_name, Uuid::new_v4()));
    let temp_sha = target_dir.join(format!("{}.{}.part", EXPECTED_SHA256_ASSET, Uuid::new_v4()));

    let outcome = (|| -> Result<String> {
        http_download_to_file_cancellable(
            &assets.zip_url,
            &temp_zip,
            MAX_ZIP_BYTES,
            DOWNLOAD_CONNECT_TIMEOUT_MS,
            DOWNLOAD_RECEIVE_TIMEOUT_MS,
            cancel,
        )
        .context("download release ZIP archive")?;
        ensure!(
            !cancel.load(AtomicOrdering::Relaxed),
            "update download cancelled"
        );
        let verified = verify_sha256_file(&temp_zip, &expected_hash)?;
        // Atomically replace without deleting a previously verified ZIP first.
        atomic_replace_file(&temp_zip, &final_zip).context("finalize verified release archive")?;
        let sha_content = format!("{verified}  {}\n", assets.zip_name);
        if fs::write(&temp_sha, sha_content).is_ok()
            && atomic_replace_file(&temp_sha, &final_sha).is_err()
        {
            let _ = fs::remove_file(&temp_sha);
        }
        Ok(verified)
    })();

    if outcome.is_err() {
        let _ = fs::remove_file(&temp_zip);
        let _ = fs::remove_file(&temp_sha);
    }

    let sha256 = outcome?;
    Ok(VerifiedDownload {
        version: release.version.clone(),
        zip_path: final_zip,
        sha256,
    })
}

struct WinHttpHandle(*mut c_void);

impl WinHttpHandle {
    fn new(raw: *mut c_void, context: &str) -> Result<Self> {
        if raw.is_null() {
            return Err(io::Error::last_os_error()).with_context(|| context.to_string());
        }
        Ok(Self(raw))
    }

    fn raw(&self) -> *mut c_void {
        self.0
    }
}

impl Drop for WinHttpHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                WinHttpCloseHandle(self.0);
            }
        }
    }
}

fn open_winhttp_session(connect_timeout_ms: i32, receive_timeout_ms: i32) -> Result<WinHttpHandle> {
    let agent = wide(USER_AGENT);
    let raw = unsafe {
        WinHttpOpen(
            agent.as_ptr(),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            null(),
            null(),
            0,
        )
    };
    let raw = if raw.is_null() {
        unsafe {
            WinHttpOpen(
                agent.as_ptr(),
                WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
                null(),
                null(),
                0,
            )
        }
    } else {
        raw
    };
    let session = WinHttpHandle::new(raw, "open WinHTTP session")?;
    let ok = unsafe {
        WinHttpSetTimeouts(
            session.raw(),
            connect_timeout_ms,
            connect_timeout_ms,
            connect_timeout_ms,
            receive_timeout_ms,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error()).context("configure WinHTTP timeouts");
    }
    let tls_both = WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_2 | WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_3;
    let tls_set = unsafe {
        WinHttpSetOption(
            session.raw(),
            WINHTTP_OPTION_SECURE_PROTOCOLS,
            (&raw const tls_both).cast(),
            size_of::<u32>() as u32,
        )
    };
    if tls_set == 0 {
        let tls12 = WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_2;
        let _ = unsafe {
            WinHttpSetOption(
                session.raw(),
                WINHTTP_OPTION_SECURE_PROTOCOLS,
                (&raw const tls12).cast(),
                size_of::<u32>() as u32,
            )
        };
    }
    Ok(session)
}

fn http_get_bytes(
    url: &str,
    headers: &[&str],
    max_bytes: usize,
    timeout_ms: i32,
) -> Result<Vec<u8>> {
    let mut output = Vec::new();
    http_stream_get(
        url,
        headers,
        max_bytes as u64,
        timeout_ms,
        timeout_ms,
        |chunk| {
            output.extend_from_slice(chunk);
            Ok(())
        },
    )?;
    Ok(output)
}

fn http_download_to_file_cancellable(
    url: &str,
    destination: &Path,
    max_bytes: u64,
    connect_timeout_ms: i32,
    receive_timeout_ms: i32,
    cancel: &AtomicBool,
) -> Result<()> {
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(destination)
        .with_context(|| format!("create download file {}", destination.display()))?;
    http_stream_get(
        url,
        &[],
        max_bytes,
        connect_timeout_ms,
        receive_timeout_ms,
        |chunk| {
            ensure!(
                !cancel.load(AtomicOrdering::Relaxed),
                "update download cancelled"
            );
            file.write_all(chunk)?;
            Ok(())
        },
    )?;
    file.sync_all()?;
    Ok(())
}

fn http_stream_get(
    initial_url: &str,
    headers: &[&str],
    max_bytes: u64,
    connect_timeout_ms: i32,
    receive_timeout_ms: i32,
    mut sink: impl FnMut(&[u8]) -> Result<()>,
) -> Result<()> {
    let session = open_winhttp_session(connect_timeout_ms, receive_timeout_ms)?;
    let mut current_url = initial_url.to_string();

    for hop in 0..=MAX_REDIRECTS {
        let parsed = parse_https_url(&current_url)?;
        ensure!(
            is_trusted_host(&parsed.host),
            "refusing to connect to untrusted host {}",
            parsed.host
        );

        let host_w = wide(&parsed.host);
        let path_w = wide(&parsed.path);
        let connect = WinHttpHandle::new(
            unsafe { WinHttpConnect(session.raw(), host_w.as_ptr(), parsed.port, 0) },
            "connect WinHTTP host",
        )?;
        let request = WinHttpHandle::new(
            unsafe {
                WinHttpOpenRequest(
                    connect.raw(),
                    w!("GET"),
                    path_w.as_ptr(),
                    null(),
                    null(),
                    null(),
                    WINHTTP_FLAG_SECURE,
                )
            },
            "open WinHTTP HTTPS request",
        )?;

        let disable_redirects = WINHTTP_DISABLE_REDIRECTS;
        if unsafe {
            WinHttpSetOption(
                request.raw(),
                WINHTTP_OPTION_DISABLE_FEATURE,
                (&raw const disable_redirects).cast(),
                size_of::<u32>() as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error()).context("configure WinHTTP redirect policy");
        }

        // Only forward API headers on the initial GitHub API host, never to CDN redirects.
        if hop == 0 {
            for header in headers {
                let header_w = wide(header);
                if unsafe {
                    WinHttpAddRequestHeaders(
                        request.raw(),
                        header_w.as_ptr(),
                        u32::MAX,
                        WINHTTP_ADDREQ_FLAG_ADD | WINHTTP_ADDREQ_FLAG_REPLACE,
                    )
                } == 0
                {
                    return Err(io::Error::last_os_error()).context("add WinHTTP request header");
                }
            }
        }

        if unsafe { WinHttpSendRequest(request.raw(), null(), 0, null(), 0, 0, 0) } == 0 {
            return Err(io::Error::last_os_error()).context("send HTTPS update request");
        }
        if unsafe { WinHttpReceiveResponse(request.raw(), null_mut()) } == 0 {
            return Err(io::Error::last_os_error()).context("receive HTTPS update response");
        }

        let mut status: u32 = 0;
        let mut status_len = size_of::<u32>() as u32;
        if unsafe {
            WinHttpQueryHeaders(
                request.raw(),
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                null(),
                (&raw mut status).cast(),
                &mut status_len,
                null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error()).context("read HTTPS status code");
        }

        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            ensure!(hop < MAX_REDIRECTS, "too many HTTPS redirects");
            let location = query_location_header(request.raw())?;
            current_url = resolve_redirect_url(&parsed, &location)?;
            continue;
        }

        ensure!(status == 200, "unexpected HTTP status {status}");

        let mut total: u64 = 0;
        let mut buffer = vec![0u8; 32 * 1024];
        loop {
            let mut available: u32 = 0;
            if unsafe { WinHttpQueryDataAvailable(request.raw(), &mut available) } == 0 {
                return Err(io::Error::last_os_error()).context("query HTTPS response length");
            }
            if available == 0 {
                break;
            }
            let to_read = (available as usize).min(buffer.len());
            let mut read: u32 = 0;
            if unsafe {
                WinHttpReadData(
                    request.raw(),
                    buffer.as_mut_ptr().cast(),
                    to_read as u32,
                    &mut read,
                )
            } == 0
            {
                return Err(io::Error::last_os_error()).context("read HTTPS response body");
            }
            if read == 0 {
                break;
            }
            total = total.saturating_add(u64::from(read));
            ensure!(total <= max_bytes, "HTTPS response exceeded size limit");
            sink(&buffer[..read as usize])?;
        }
        return Ok(());
    }

    bail!("too many HTTPS redirects")
}

fn query_location_header(request: *mut c_void) -> Result<String> {
    let mut byte_len: u32 = 0;
    unsafe {
        WinHttpQueryHeaders(
            request,
            WINHTTP_QUERY_LOCATION,
            null(),
            null_mut(),
            &mut byte_len,
            null_mut(),
        );
    }
    ensure!(
        (2..=16 * 1024).contains(&byte_len),
        "missing or invalid redirect Location header"
    );
    let mut wide_buf = vec![0u16; (byte_len as usize).div_ceil(2)];
    if unsafe {
        WinHttpQueryHeaders(
            request,
            WINHTTP_QUERY_LOCATION,
            null(),
            wide_buf.as_mut_ptr().cast(),
            &mut byte_len,
            null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error()).context("read HTTPS redirect Location");
    }
    let units = (byte_len as usize / 2).min(wide_buf.len());
    let location = String::from_utf16(&wide_buf[..units]).context("decode redirect Location")?;
    Ok(location.trim_end_matches('\0').trim().to_string())
}

fn resolve_redirect_url(current: &HttpsUrl, location: &str) -> Result<String> {
    if location.starts_with("https://") {
        let parsed = parse_https_url(location)?;
        ensure!(
            is_trusted_host(&parsed.host),
            "refusing redirect to untrusted host {}",
            parsed.host
        );
        return Ok(location.to_string());
    }
    if location.starts_with('/') && !location.starts_with("//") {
        let authority = if current.port == INTERNET_DEFAULT_HTTPS_PORT {
            current.host.clone()
        } else {
            format!("{}:{}", current.host, current.port)
        };
        return Ok(format!("https://{authority}{location}"));
    }
    bail!("refusing non-HTTPS or unsupported redirect target")
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum UpdatePhase {
    Idle,
    Checking {
        previous: Option<ReleaseInfo>,
    },
    UpToDate {
        latest: Option<SemVer>,
        show_notice: bool,
    },
    Available(ReleaseInfo),
    Downloading(ReleaseInfo),
    Downloaded {
        release: ReleaseInfo,
        zip_path: PathBuf,
        sha256: String,
    },
    Error {
        message: String,
        release: Option<ReleaseInfo>,
        show_notice: bool,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CheckReaction {
    pub notify_balloon: Option<ReleaseInfo>,
    pub persist_notified_version: Option<String>,
    pub manual: bool,
}

pub struct UpdateTracker {
    current: SemVer,
    enabled: bool,
    phase: UpdatePhase,
    verified_download: Option<VerifiedDownload>,
    last_notified_version: Option<String>,
    last_checked_utc_ms: Option<u64>,
    next_auto_check_at: Option<Instant>,
    active_check_manual: bool,
}

impl UpdateTracker {
    pub fn new(
        current: SemVer,
        enabled: bool,
        last_notified_version: Option<String>,
        now: Instant,
    ) -> Self {
        Self {
            current,
            enabled,
            phase: UpdatePhase::Idle,
            verified_download: None,
            last_notified_version,
            last_checked_utc_ms: None,
            next_auto_check_at: enabled.then_some(now + STARTUP_CHECK_DELAY),
            active_check_manual: false,
        }
    }

    pub fn current(&self) -> &SemVer {
        &self.current
    }

    pub fn phase(&self) -> &UpdatePhase {
        &self.phase
    }

    pub fn is_checking(&self) -> bool {
        matches!(self.phase, UpdatePhase::Checking { .. })
    }

    pub fn is_downloading(&self) -> bool {
        matches!(self.phase, UpdatePhase::Downloading(_))
    }

    pub fn available_release(&self) -> Option<&ReleaseInfo> {
        match &self.phase {
            UpdatePhase::Available(release)
            | UpdatePhase::Downloading(release)
            | UpdatePhase::Downloaded { release, .. } => Some(release),
            UpdatePhase::Checking { previous } => previous.as_ref(),
            UpdatePhase::Error { release, .. } => release.as_ref(),
            UpdatePhase::Idle | UpdatePhase::UpToDate { .. } => None,
        }
    }

    pub fn downloaded_path(&self) -> Option<&Path> {
        match &self.phase {
            UpdatePhase::Downloaded { zip_path, .. } => Some(zip_path.as_path()),
            _ => None,
        }
    }

    pub fn verify_before_reveal(&mut self) -> Result<PathBuf> {
        let (release, zip_path, sha256) = match &self.phase {
            UpdatePhase::Downloaded {
                release,
                zip_path,
                sha256,
            } => (release.clone(), zip_path.clone(), sha256.clone()),
            _ => bail!("no verified update archive is ready"),
        };
        match verify_sha256_file(&zip_path, &sha256) {
            Ok(_) => Ok(zip_path),
            Err(error) => {
                self.verified_download = None;
                let message = format!("verified update file changed or missing: {error:#}");
                self.phase = UpdatePhase::Error {
                    message: message.clone(),
                    release: Some(release),
                    show_notice: true,
                };
                bail!("{message}");
            }
        }
    }

    pub fn reverify_downloaded_state(&mut self) -> bool {
        let UpdatePhase::Downloaded {
            release,
            zip_path,
            sha256,
        } = &self.phase
        else {
            return true;
        };
        if verify_sha256_file(zip_path, sha256).is_ok() {
            return true;
        }
        let release = release.clone();
        self.verified_download = None;
        self.phase = UpdatePhase::Available(release);
        false
    }

    pub fn set_enabled(&mut self, enabled: bool, now: Instant) {
        self.enabled = enabled;
        self.next_auto_check_at = if enabled {
            Some(now + CHECK_INTERVAL)
        } else {
            None
        };
    }

    pub fn should_auto_check(&self, now: Instant) -> bool {
        self.enabled
            && !self.is_checking()
            && !self.is_downloading()
            && self
                .next_auto_check_at
                .is_some_and(|scheduled| now >= scheduled)
    }

    pub fn begin_check(&mut self, manual: bool, now: Instant) -> bool {
        if self.is_checking() || self.is_downloading() {
            return false;
        }
        let previous = self.available_release().cloned();
        self.phase = UpdatePhase::Checking { previous };
        self.active_check_manual = manual;
        if self.enabled {
            self.next_auto_check_at = Some(now + CHECK_INTERVAL);
        }
        true
    }

    pub fn apply_check_result(
        &mut self,
        result: Result<CheckOutcome>,
        checked_at_ms: u64,
        now: Instant,
    ) -> CheckReaction {
        let manual = self.active_check_manual;
        self.active_check_manual = false;
        self.last_checked_utc_ms = Some(checked_at_ms);
        if self.enabled {
            self.next_auto_check_at = Some(now + CHECK_INTERVAL);
        }
        let previous = match &self.phase {
            UpdatePhase::Checking { previous } => previous.clone(),
            _ => self.available_release().cloned(),
        };

        match result {
            Ok(CheckOutcome::UpdateAvailable(release)) => {
                let version_key = release.version.to_string();
                let already_notified = self.last_notified_version.as_deref() == Some(&version_key);
                let persist_notified_version = if !already_notified {
                    self.last_notified_version = Some(version_key.clone());
                    Some(version_key)
                } else {
                    None
                };
                let notify_balloon = if !already_notified {
                    Some(release.clone())
                } else {
                    None
                };
                // Preserve verified download across same-version rechecks ONLY if on-disk SHA-256 still matches.
                let still_verified = self
                    .verified_download
                    .as_ref()
                    .filter(|dl| dl.version == release.version)
                    .and_then(|dl| {
                        verify_sha256_file(&dl.zip_path, &dl.sha256)
                            .ok()
                            .map(|_| dl.clone())
                    });
                if let Some(dl) = still_verified {
                    self.phase = UpdatePhase::Downloaded {
                        release,
                        zip_path: dl.zip_path,
                        sha256: dl.sha256,
                    };
                } else {
                    if self
                        .verified_download
                        .as_ref()
                        .is_some_and(|dl| dl.version == release.version)
                    {
                        self.verified_download = None;
                    }
                    self.phase = UpdatePhase::Available(release);
                }
                CheckReaction {
                    notify_balloon,
                    persist_notified_version,
                    manual,
                }
            }
            Ok(CheckOutcome::UpToDate { latest, .. }) => {
                self.verified_download = None;
                self.phase = UpdatePhase::UpToDate {
                    latest,
                    show_notice: manual,
                };
                CheckReaction {
                    notify_balloon: None,
                    persist_notified_version: None,
                    manual,
                }
            }
            Err(error) => {
                // Keep a verified download intact if a background recheck failed.
                let retained = previous.as_ref().and_then(|rel| {
                    self.verified_download
                        .as_ref()
                        .filter(|dl| dl.version == rel.version)
                        .and_then(|dl| {
                            verify_sha256_file(&dl.zip_path, &dl.sha256)
                                .ok()
                                .map(|_| (rel.clone(), dl.clone()))
                        })
                });
                if !manual && let Some((release, dl)) = retained {
                    self.phase = UpdatePhase::Downloaded {
                        release,
                        zip_path: dl.zip_path,
                        sha256: dl.sha256,
                    };
                } else {
                    self.phase = UpdatePhase::Error {
                        message: format!("{error:#}"),
                        release: previous,
                        show_notice: manual,
                    };
                }
                CheckReaction {
                    notify_balloon: None,
                    persist_notified_version: None,
                    manual,
                }
            }
        }
    }

    pub fn begin_download(&mut self) -> Option<ReleaseInfo> {
        if self.is_downloading() || self.is_checking() {
            return None;
        }
        let release = match &self.phase {
            UpdatePhase::Available(release) => release.clone(),
            UpdatePhase::Error {
                release: Some(release),
                ..
            } => release.clone(),
            _ => return None,
        };
        release.assets.as_ref()?;
        self.phase = UpdatePhase::Downloading(release.clone());
        Some(release)
    }

    pub fn apply_download_result(&mut self, result: Result<VerifiedDownload>) {
        let release = match &self.phase {
            UpdatePhase::Downloading(release) => Some(release.clone()),
            _ => self.available_release().cloned(),
        };
        match (result, release) {
            (Ok(download), Some(release)) => {
                self.verified_download = Some(download.clone());
                self.phase = UpdatePhase::Downloaded {
                    release,
                    zip_path: download.zip_path,
                    sha256: download.sha256,
                };
            }
            (Err(error), release) => {
                self.phase = UpdatePhase::Error {
                    message: format!("{error:#}"),
                    release,
                    show_notice: true,
                };
            }
            (Ok(_), None) => {
                self.phase = UpdatePhase::Idle;
            }
        }
    }

    pub fn dismiss_notice(&mut self) {
        match &mut self.phase {
            UpdatePhase::UpToDate { show_notice, .. } => *show_notice = false,
            UpdatePhase::Error {
                release: None,
                show_notice,
                ..
            } => *show_notice = false,
            _ => {}
        }
    }

    pub fn snapshot(&self) -> Value {
        let (status, latest, release_url, download_available, downloaded_path, sha256, error) =
            match &self.phase {
                UpdatePhase::Idle => ("idle", None, None, false, None, None, None),
                UpdatePhase::Checking { previous } => (
                    "checking",
                    previous.as_ref().map(|r| r.version.to_string()),
                    previous.as_ref().map(|r| r.html_url.as_str()),
                    previous.as_ref().is_some_and(|r| r.assets.is_some()),
                    None,
                    None,
                    None,
                ),
                UpdatePhase::UpToDate { latest, .. } => (
                    "up_to_date",
                    latest
                        .as_ref()
                        .map(ToString::to_string)
                        .or_else(|| Some(self.current.to_string())),
                    None,
                    false,
                    None,
                    None,
                    None,
                ),
                UpdatePhase::Available(release) => (
                    "available",
                    Some(release.version.to_string()),
                    Some(release.html_url.as_str()),
                    release.assets.is_some(),
                    None,
                    None,
                    None,
                ),
                UpdatePhase::Downloading(release) => (
                    "downloading",
                    Some(release.version.to_string()),
                    Some(release.html_url.as_str()),
                    release.assets.is_some(),
                    None,
                    None,
                    None,
                ),
                UpdatePhase::Downloaded {
                    release,
                    zip_path,
                    sha256,
                } => (
                    "downloaded",
                    Some(release.version.to_string()),
                    Some(release.html_url.as_str()),
                    true,
                    Some(zip_path.display().to_string()),
                    Some(sha256.as_str()),
                    None,
                ),
                UpdatePhase::Error {
                    message, release, ..
                } => (
                    "error",
                    release.as_ref().map(|r| r.version.to_string()),
                    release.as_ref().map(|r| r.html_url.as_str()),
                    release.as_ref().is_some_and(|r| r.assets.is_some()),
                    None,
                    None,
                    Some(message.as_str()),
                ),
            };
        let update_available = self.available_release().is_some();
        json!({
            "enabled": self.enabled,
            "status": status,
            "checking": self.is_checking(),
            "current_version": self.current.to_string(),
            "latest_version": latest,
            "update_available": update_available,
            "release_url": release_url,
            "download_available": download_available,
            "downloaded_path": downloaded_path,
            "downloaded_sha256": sha256,
            "last_checked_utc_ms": self.last_checked_utc_ms,
            "last_notified_version": self.last_notified_version,
            "error": error,
        })
    }
}

/// Copies UTF-16 code units into a fixed NUL-terminated buffer without splitting surrogate pairs.
pub fn copy_wide_truncated(dest: &mut [u16], text: &str) {
    dest.fill(0);
    if dest.len() <= 1 {
        return;
    }
    let max_units = dest.len() - 1;
    let mut index = 0;
    for ch in text.chars() {
        let mut encoded = [0u16; 2];
        let units = ch.encode_utf16(&mut encoded);
        if index + units.len() > max_units {
            break;
        }
        dest[index..index + units.len()].copy_from_slice(units);
        index += units.len();
    }
    dest[index] = 0;
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_release_json(
        tag: &str,
        draft: bool,
        prerelease: bool,
        include_assets: bool,
    ) -> Vec<u8> {
        let assets = if include_assets {
            json!([
                {
                    "name": EXPECTED_ZIP_ASSET,
                    "browser_download_url": format!(
                        "https://github.com/Token-Rap/HomePod-SoundBridge/releases/download/{tag}/{EXPECTED_ZIP_ASSET}"
                    ),
                    "size": 1024 * 1024
                },
                {
                    "name": EXPECTED_SHA256_ASSET,
                    "browser_download_url": format!(
                        "https://github.com/Token-Rap/HomePod-SoundBridge/releases/download/{tag}/{EXPECTED_SHA256_ASSET}"
                    ),
                    "size": 104
                }
            ])
        } else {
            json!([])
        };
        serde_json::to_vec(&json!({
            "tag_name": tag,
            "name": format!("HomePod SoundBridge {tag}"),
            "html_url": format!("https://github.com/Token-Rap/HomePod-SoundBridge/releases/tag/{tag}"),
            "draft": draft,
            "prerelease": prerelease,
            "published_at": "2026-12-17T08:00:00Z",
            "assets": assets
        }))
        .unwrap()
    }

    #[test]
    fn semver_parsing_and_ordering_follow_spec() -> Result<()> {
        assert_eq!(SemVer::parse("v0.2.1")?, SemVer::parse("0.2.1")?);
        assert_eq!(
            SemVer::parse("V1.2.3+meta.1")?,
            SemVer::parse("1.2.3+meta.2")?
        );
        assert!(SemVer::parse("0.2.1")? > SemVer::parse("0.2.0")?);
        assert!(SemVer::parse("0.10.0")? > SemVer::parse("0.2.9")?);
        assert!(SemVer::parse("1.0.0")? > SemVer::parse("0.99.99")?);
        assert!(SemVer::parse("1.0.0")? > SemVer::parse("1.0.0-rc.1")?);
        assert!(SemVer::parse("1.0.0-alpha.2")? < SemVer::parse("1.0.0-alpha.10")?);
        assert!(SemVer::parse("1.0.0-1")? < SemVer::parse("1.0.0-alpha")?);
        assert!(SemVer::parse("1.0.0-rc.1")?.is_prerelease());
        assert!(!SemVer::parse("1.0.0+20261217")?.is_prerelease());

        for invalid in [
            "",
            "v",
            "1.0",
            "1.0.0.0",
            "01.2.3",
            "1.02.3",
            "1.2.3-",
            "1.2.3+",
            "1.2.3-01",
            "1.2.3-bad_char",
            "abc.def.ghi",
        ] {
            assert!(
                SemVer::parse(invalid).is_err(),
                "expected invalid semver: {invalid:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn github_release_payload_parsing_handles_stable_draft_prerelease_and_assets() -> Result<()> {
        let current = SemVer::parse("0.2.0")?;

        let newer =
            parse_github_release(&sample_release_json("v0.2.1", false, false, true), &current)?;
        let CheckOutcome::UpdateAvailable(info) = newer else {
            bail!("expected UpdateAvailable");
        };
        assert_eq!(info.version, SemVer::parse("0.2.1")?);
        assert_eq!(info.tag, "v0.2.1");
        assert!(info.assets.is_some());
        assert_eq!(
            info.html_url,
            "https://github.com/Token-Rap/HomePod-SoundBridge/releases/tag/v0.2.1"
        );

        let same =
            parse_github_release(&sample_release_json("v0.2.0", false, false, true), &current)?;
        assert_eq!(
            same,
            CheckOutcome::UpToDate {
                current: current.clone(),
                latest: Some(SemVer::parse("0.2.0")?),
            }
        );

        let older =
            parse_github_release(&sample_release_json("v0.1.9", false, false, true), &current)?;
        assert_eq!(
            older,
            CheckOutcome::UpToDate {
                current: current.clone(),
                latest: Some(SemVer::parse("0.1.9")?),
            }
        );

        let draft =
            parse_github_release(&sample_release_json("v0.3.0", true, false, true), &current)?;
        assert_eq!(
            draft,
            CheckOutcome::UpToDate {
                current: current.clone(),
                latest: None,
            }
        );

        let prerelease_flag =
            parse_github_release(&sample_release_json("v0.3.0", false, true, true), &current)?;
        assert_eq!(
            prerelease_flag,
            CheckOutcome::UpToDate {
                current: current.clone(),
                latest: None,
            }
        );

        let prerelease_tag = parse_github_release(
            &sample_release_json("v0.3.0-beta.1", false, false, true),
            &current,
        )?;
        assert_eq!(
            prerelease_tag,
            CheckOutcome::UpToDate {
                current: current.clone(),
                latest: None,
            }
        );

        let no_assets = parse_github_release(
            &sample_release_json("v0.2.2", false, false, false),
            &current,
        )?;
        let CheckOutcome::UpdateAvailable(no_assets_info) = no_assets else {
            bail!("expected UpdateAvailable without assets");
        };
        assert!(no_assets_info.assets.is_none());

        // Untrusted release URL and asset URLs must be rejected/sanitized.
        let untrusted = serde_json::to_vec(&json!({
            "tag_name": "v0.2.5",
            "name": "Suspicious\nRelease",
            "html_url": "https://evil.example.com/releases/tag/v0.2.5",
            "draft": false,
            "prerelease": false,
            "assets": [
                {
                    "name": EXPECTED_ZIP_ASSET,
                    "browser_download_url": "http://github.com/Token-Rap/HomePod-SoundBridge/releases/download/v0.2.5/HomePod-SoundBridge-windows-x64.zip",
                    "size": 100
                },
                {
                    "name": EXPECTED_SHA256_ASSET,
                    "browser_download_url": "https://evil.example.com/fake.sha256",
                    "size": 100
                }
            ]
        }))?;
        let CheckOutcome::UpdateAvailable(sanitized) = parse_github_release(&untrusted, &current)?
        else {
            bail!("expected UpdateAvailable");
        };
        assert_eq!(sanitized.html_url, RELEASES_PAGE_URL);
        assert!(sanitized.assets.is_none());
        assert_eq!(sanitized.title, "Suspicious Release");
        Ok(())
    }

    #[test]
    fn sha256_manifest_parsing_and_verification_reject_mismatch_and_tampering() -> Result<()> {
        let payload = b"HomePod SoundBridge release archive bytes";
        let expected = hex::encode(Sha256::digest(payload));

        // Standard `build-release.ps1` format: `<hex>  <filename>\n`
        let manifest = format!("{expected}  {EXPECTED_ZIP_ASSET}\n");
        assert_eq!(
            parse_sha256_manifest(&manifest, EXPECTED_ZIP_ASSET)?,
            expected
        );

        // Uppercase + binary asterisk prefix format
        let upper_manifest = format!("{} *{EXPECTED_ZIP_ASSET}\r\n", expected.to_uppercase());
        assert_eq!(
            parse_sha256_manifest(&upper_manifest, EXPECTED_ZIP_ASSET)?,
            expected
        );

        // Bare single-line hash
        assert_eq!(
            parse_sha256_manifest(&expected, EXPECTED_ZIP_ASSET)?,
            expected
        );

        // Wrong filename must fail
        let wrong_file = format!("{expected}  other-file.zip\n");
        assert!(parse_sha256_manifest(&wrong_file, EXPECTED_ZIP_ASSET).is_err());

        // Malformed/short hash must fail
        assert!(
            parse_sha256_manifest(
                "abcd1234  HomePod-SoundBridge-windows-x64.zip",
                EXPECTED_ZIP_ASSET
            )
            .is_err()
        );

        // Bytes verification
        assert_eq!(verify_sha256_bytes(payload, &expected)?, expected);
        assert!(verify_sha256_bytes(b"tampered bytes", &expected).is_err());

        // File verification
        let dir = std::env::temp_dir().join(format!("soundbridge-sha-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir)?;
        let file_path = dir.join(EXPECTED_ZIP_ASSET);
        fs::write(&file_path, payload)?;
        assert_eq!(verify_sha256_file(&file_path, &expected)?, expected);
        fs::write(&file_path, b"corrupted archive")?;
        assert!(verify_sha256_file(&file_path, &expected).is_err());
        fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    fn https_url_and_redirect_validation_enforce_github_https_only() -> Result<()> {
        assert!(is_trusted_github_asset_url(
            "https://github.com/Token-Rap/HomePod-SoundBridge/releases/download/v0.2.1/HomePod-SoundBridge-windows-x64.zip"
        ));
        assert!(is_trusted_github_asset_url(
            "https://objects.githubusercontent.com/github-production-release-asset-2e65be/123"
        ));
        assert!(is_trusted_github_asset_url(
            "https://release-assets.githubusercontent.com/foo/bar"
        ));
        assert!(!is_trusted_github_asset_url(
            "http://github.com/Token-Rap/HomePod-SoundBridge/releases/download/v0.2.1/file.zip"
        ));
        assert!(!is_trusted_github_asset_url(
            "https://user:pass@github.com/Token-Rap/HomePod-SoundBridge/releases"
        ));
        assert!(!is_trusted_github_asset_url(
            "https://github.com.evil.example/file.zip"
        ));
        assert!(!is_trusted_release_page_url(
            "https://github.com/OtherOrg/OtherRepo/releases/tag/v1.0.0"
        ));

        let origin = parse_https_url(LATEST_RELEASE_URL)?;
        assert_eq!(
            resolve_redirect_url(&origin, "/repos/Token-Rap/HomePod-SoundBridge/releases/1")?,
            "https://api.github.com/repos/Token-Rap/HomePod-SoundBridge/releases/1"
        );
        assert!(resolve_redirect_url(&origin, "http://api.github.com/downgrade").is_err());
        assert!(resolve_redirect_url(&origin, "https://untrusted.example.com/x").is_err());
        Ok(())
    }

    #[test]
    fn update_tracker_deduplicates_notifications_and_tracks_state_transitions() -> Result<()> {
        let t0 = Instant::now();
        let current = SemVer::parse("0.2.0")?;
        let mut tracker = UpdateTracker::new(current.clone(), true, None, t0);

        // Not due immediately at launch; due after STARTUP_CHECK_DELAY.
        assert!(!tracker.should_auto_check(t0));
        let t1 = t0 + STARTUP_CHECK_DELAY;
        assert!(tracker.should_auto_check(t1));

        // Start automatic check; overlapping checks are prevented.
        assert!(tracker.begin_check(false, t1));
        assert!(!tracker.begin_check(true, t1));
        assert!(tracker.is_checking());

        let CheckOutcome::UpdateAvailable(v021) =
            parse_github_release(&sample_release_json("v0.2.1", false, false, true), &current)?
        else {
            bail!("expected UpdateAvailable");
        };

        // First discovery of v0.2.1 pushes notification and requests persistence.
        let r1 =
            tracker.apply_check_result(Ok(CheckOutcome::UpdateAvailable(v021.clone())), 1000, t1);
        assert_eq!(
            r1.notify_balloon.as_ref().map(|r| &r.tag),
            Some(&"v0.2.1".to_string())
        );
        assert_eq!(r1.persist_notified_version.as_deref(), Some("0.2.1"));
        assert!(!r1.manual);
        assert_eq!(tracker.snapshot()["status"], "available");
        assert_eq!(tracker.snapshot()["latest_version"], "0.2.1");
        assert_eq!(tracker.snapshot()["update_available"], true);

        // Not due again until CHECK_INTERVAL elapses.
        assert!(!tracker.should_auto_check(t1 + Duration::from_secs(60)));
        let t2 = t1 + CHECK_INTERVAL;
        assert!(tracker.should_auto_check(t2));

        // Re-discovering v0.2.1 does NOT spam another balloon notification.
        assert!(tracker.begin_check(false, t2));
        let r2 =
            tracker.apply_check_result(Ok(CheckOutcome::UpdateAvailable(v021.clone())), 2000, t2);
        assert!(r2.notify_balloon.is_none());
        assert!(r2.persist_notified_version.is_none());

        // Simulating app restart with persisted `last_notified_version = Some("0.2.1")`
        // still suppresses duplicate notification for v0.2.1, but DOES notify for v0.2.2!
        let mut restarted = UpdateTracker::new(current.clone(), true, Some("0.2.1".into()), t2);
        assert!(restarted.begin_check(false, t2 + STARTUP_CHECK_DELAY));
        let r_dup = restarted.apply_check_result(
            Ok(CheckOutcome::UpdateAvailable(v021.clone())),
            3000,
            t2 + STARTUP_CHECK_DELAY,
        );
        assert!(r_dup.notify_balloon.is_none());
        assert!(r_dup.persist_notified_version.is_none());

        let CheckOutcome::UpdateAvailable(v022) =
            parse_github_release(&sample_release_json("v0.2.2", false, false, true), &current)?
        else {
            bail!("expected UpdateAvailable");
        };
        assert!(restarted.begin_check(false, t2 + CHECK_INTERVAL));
        let r_new = restarted.apply_check_result(
            Ok(CheckOutcome::UpdateAvailable(v022.clone())),
            4000,
            t2 + CHECK_INTERVAL,
        );
        assert_eq!(
            r_new.notify_balloon.as_ref().map(|r| &r.tag),
            Some(&"v0.2.2".to_string())
        );
        assert_eq!(r_new.persist_notified_version.as_deref(), Some("0.2.2"));

        // Download flow: Available -> Downloading -> Error (retains release) -> Downloading -> Downloaded.
        let dl_release = restarted
            .begin_download()
            .context("expected downloadable release")?;
        assert_eq!(dl_release.tag, "v0.2.2");
        assert!(restarted.is_downloading());
        assert_eq!(restarted.snapshot()["status"], "downloading");

        restarted.apply_download_result(Err(anyhow::anyhow!("SHA-256 mismatch")));
        assert_eq!(restarted.snapshot()["status"], "error");
        assert_eq!(restarted.snapshot()["update_available"], true);
        assert!(restarted.available_release().is_some());

        // Retry download succeeds.
        assert!(restarted.begin_download().is_some());
        restarted.apply_download_result(Ok(VerifiedDownload {
            version: v022.version.clone(),
            zip_path: PathBuf::from(r"C:\Temp\HomePod-SoundBridge-windows-x64.zip"),
            sha256: "a".repeat(64),
        }));
        assert_eq!(restarted.snapshot()["status"], "downloaded");
        assert_eq!(restarted.snapshot()["downloaded_sha256"], "a".repeat(64));

        // Disabling automatic check stops scheduled checks.
        restarted.set_enabled(false, t2 + CHECK_INTERVAL);
        assert!(!restarted.should_auto_check(t2 + CHECK_INTERVAL * 10));
        Ok(())
    }

    #[test]
    fn copy_wide_truncated_never_splits_surrogate_pairs_and_always_terminates() {
        let mut small = [0xFFFFu16; 4];
        copy_wide_truncated(&mut small, "A🎵B");
        // 'A' (1 unit) + '🎵' (2 units) = 3 units + NUL = 4 units total.
        assert_eq!(small[3], 0);
        assert_eq!(String::from_utf16(&small[..3]).unwrap(), "A🎵");

        let mut tighter = [0xFFFFu16; 3];
        copy_wide_truncated(&mut tighter, "A🎵B");
        // Only 2 units available before NUL; '🎵' takes 2 units so it must not be half-written.
        assert_eq!(tighter[1], 0);
        assert_eq!(String::from_utf16(&tighter[..1]).unwrap(), "A");
    }

    #[test]
    fn downloaded_state_survives_same_version_recheck_and_detects_replaced_zip() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("soundbridge-upd-recheck-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir)?;
        let zip_path = dir.join(EXPECTED_ZIP_ASSET);
        let original = b"verified release zip bytes";
        fs::write(&zip_path, original)?;
        let sha256 = hex::encode(Sha256::digest(original));

        let t0 = Instant::now();
        let current = SemVer::parse("0.2.3")?;
        let CheckOutcome::UpdateAvailable(v024) =
            parse_github_release(&sample_release_json("v0.2.4", false, false, true), &current)?
        else {
            bail!("expected UpdateAvailable");
        };

        let mut tracker = UpdateTracker::new(current, true, None, t0);
        assert!(tracker.begin_check(true, t0));
        tracker.apply_check_result(Ok(CheckOutcome::UpdateAvailable(v024.clone())), 1_000, t0);
        assert!(tracker.begin_download().is_some());
        tracker.apply_download_result(Ok(VerifiedDownload {
            version: v024.version.clone(),
            zip_path: zip_path.clone(),
            sha256: sha256.clone(),
        }));
        assert_eq!(tracker.snapshot()["status"], "downloaded");

        // Same-version recheck with intact ZIP must PRESERVE Downloaded state!
        assert!(tracker.begin_check(true, t0 + Duration::from_secs(5)));
        tracker.apply_check_result(
            Ok(CheckOutcome::UpdateAvailable(v024.clone())),
            6_000,
            t0 + Duration::from_secs(5),
        );
        assert_eq!(
            tracker.snapshot()["status"],
            "downloaded",
            "same-version recheck must not discard intact verified download"
        );
        assert_eq!(tracker.verify_before_reveal()?, zip_path);

        // Replace/tamper ZIP on disk: verify_before_reveal must reject and transition to actionable Error!
        fs::write(&zip_path, b"tampered zip content")?;
        assert!(tracker.verify_before_reveal().is_err());
        assert_eq!(tracker.snapshot()["status"], "error");
        assert!(tracker.available_release().is_some());
        // Retry download is immediately available.
        assert!(tracker.begin_download().is_some());

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn atomic_replace_preserves_prior_zip_on_failure_and_cleans_stale_parts() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("soundbridge-upd-atomic-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir)?;
        let final_zip = dir.join(EXPECTED_ZIP_ASSET);
        let stale_part = dir.join("old.zip.1234.part");
        let new_part = dir.join("new.zip.5678.part");

        fs::write(&final_zip, b"prior good archive")?;
        fs::write(&stale_part, b"interrupted partial download")?;
        cleanup_stale_parts(&dir);
        assert!(!stale_part.exists(), "stale .part file must be cleaned up");
        assert!(final_zip.exists(), "good final ZIP must remain untouched");

        // Failed atomic replace (non-existent source) must preserve prior good ZIP!
        assert!(atomic_replace_file(&dir.join("missing.part"), &final_zip).is_err());
        assert_eq!(fs::read(&final_zip)?, b"prior good archive");

        // Successful atomic replace swaps in the new archive cleanly.
        fs::write(&new_part, b"new verified archive")?;
        atomic_replace_file(&new_part, &final_zip)?;
        assert!(!new_part.exists());
        assert_eq!(fs::read(&final_zip)?, b"new verified archive");

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }
}
