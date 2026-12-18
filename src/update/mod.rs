//! Signed updates from GitHub Releases: WaveForm's updater (`WaveForm\ui\src\update`), ported.
//!
//! Releases are tagged `v0.1.0.0`. The trust boundary is the signed manifest, not the release host: a release
//! offers an installer, a small JSON manifest (version, URL, size, SHA-256) and a signature over the exact
//! manifest bytes. Nothing is offered unless the signature verifies against the key compiled into the app and
//! the manifest agrees with the release, and the installer's size and hash are checked while downloading and
//! again just before it runs.

pub mod crypto;
pub mod http;
mod glue;

pub use glue::{TIMER_UPDATE, check_now_manual, install_from_ui, on_result, on_timer, run_installer, schedule};

use std::fmt;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use serde::Deserialize;

const PRODUCT_NAME: &str = "SearchForm";
const REPOSITORY_OWNER: &str = "rockenrooster";
const REPOSITORY_NAME: &str = "SearchForm";
const RELEASE_TAG_PREFIX: &str = "v";
/// Tags tried, newest first, when the newest has no published release yet (CI is still building it, or it is a
/// draft or prerelease).
const RELEASE_LOOKUPS: usize = 3;
const SETUP_ASSET_NAME: &str = "SearchForm-Setup.exe";
const MANIFEST_ASSET_NAME: &str = "SearchForm-Setup.exe.manifest.json";
const MANIFEST_SIGNATURE_ASSET_NAME: &str = "SearchForm-Setup.exe.manifest.sig";
/// No window at all (it takes a second); installer\SearchForm.iss starts SearchForm again with `--updated`.
pub const INSTALLER_ARGUMENTS: &str = "/VERYSILENT /SUPPRESSMSGBOXES /NORESTART /CLOSEAPPLICATIONS";
const SMALL_RESPONSE_LIMIT: usize = 4 * 1024 * 1024;

/// The key release manifests are signed with (scripts\new-signing-key.ps1 made it). The private half is in the
/// GitHub environment `release` and `keys\` on the owner's PC; never replace it: installed copies trust only this.
pub const PUBLIC_KEY_PEM: &str = "-----BEGIN PUBLIC KEY-----
MIIBojANBgkqhkiG9w0BAQEFAAOCAY8AMIIBigKCAYEApO0W1Oql0w/v27yViHSU
ioxzXJoj4cPwvGhoGZVNP89SVyLPiVK6QFSDRliimm9rtJE+UsmzZiyuDhgXzrCs
ZvXVMg+iDjrXF/kM2T5Zpgb1ayJADK/xBCCpeaaj6pUl635aKRYGRRk2MaSYVf9h
TSlr4hQ3GHEAmTaMdFBORlWYjJCJKvfiWYtDOXvKzTNIheXHWZ9Og1uHFATbJYTQ
diVi5S8PYpYKuxNLzolJqMRu7RdzhFlnOuBPszfQJERLtYubG1Fw0/2kPfdYhJox
PIvSWOtltGS43ejVaE7KQ79gRNCGwGcZHX0FGkxOwd7WE1SMogSotszMkWh9DAeF
UWWnn12NFbkQc5PTtcMMqU92IA2qL9mJuMKlPGUKk4l7FnqCiuvEPCrd+NDLbdGb
6QuK7dE2HmBr0vAkvMl4CkEWvqZKyZMkPbxIJu2N4YR2ieq7pkOaOgPmLnqvXAAy
1uGQBIuGzj75KPFEqGIfaFj1nzCoLXym/NqQLdRplwVtAgMBAAE=
-----END PUBLIC KEY-----";

#[derive(Debug)]
pub struct Error {
    /// The Windows error code, when there is one (kept for the log's sake).
    #[allow(dead_code)]
    pub code: u32,
    pub message: String,
}

impl Error {
    pub fn msg(message: impl Into<String>) -> Error {
        Error { code: 0, message: message.into() }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Error {
        Error { code: e.raw_os_error().unwrap_or(0) as u32, message: e.to_string() }
    }
}

pub type Result<T> = std::result::Result<T, Error>;

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn from_wide_nul(w: &[u16]) -> String {
    let end = w.iter().position(|&c| c == 0).unwrap_or(w.len());
    String::from_utf16_lossy(&w[..end])
}

fn last_error() -> u32 {
    // SAFETY: plain call.
    unsafe { windows_sys::Win32::Foundation::GetLastError() }
}

/// A four-part version, as release tags use (`vX.Y.Z.W`).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Default)]
pub struct Version(pub [u32; 4]);

impl Version {
    /// Parses "1.2", "1.2.3" or "1.2.3.4", with an optional leading "v". Missing parts are zero.
    pub fn parse(text: &str) -> Option<Version> {
        let text = text.trim();
        let text = text.strip_prefix(['v', 'V']).unwrap_or(text);
        let mut parts = [0u32; 4];
        let mut count = 0;
        for part in text.split('.') {
            if count == 4 {
                return None;
            }
            let part = part.trim();
            if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            parts[count] = part.parse::<u32>().ok().filter(|value| *value <= i32::MAX as u32)?;
            count += 1;
        }
        (count >= 2).then_some(Version(parts))
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}.{}", self.0[0], self.0[1], self.0[2], self.0[3])
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct UpdateCheckResult {
    pub current_version: Version,
    pub latest_version: Option<Version>,
    pub is_update_available: bool,
    /// A newer, trusted installer exists.
    pub can_download: bool,
    pub release_url: Option<String>,
    pub download_url: Option<String>,
    pub asset_size_bytes: i64,
    pub asset_sha256: Option<String>,
    pub message: String,
    /// The check itself failed (offline, rate-limited): `message` says why.
    pub failed: bool,
}

impl UpdateCheckResult {
    fn without_release(current_version: Version, message: String, failed: bool) -> Self {
        Self {
            current_version,
            latest_version: None,
            is_update_available: false,
            can_download: false,
            release_url: None,
            download_url: None,
            asset_size_bytes: 0,
            asset_sha256: None,
            message,
            failed,
        }
    }

    fn not_found(current_version: Version) -> Self {
        Self::without_release(current_version, format!("No {PRODUCT_NAME} release was found."), false)
    }

    fn error(current_version: Version, message: String) -> Self {
        Self::without_release(current_version, message, true)
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpdateManifest {
    #[serde(default)]
    schema_version: i64,
    #[serde(default)]
    version: String,
    #[serde(default)]
    tag: String,
    #[serde(default)]
    asset_name: String,
    #[serde(default)]
    download_url: String,
    #[serde(default)]
    sha256: String,
    #[serde(default)]
    size_bytes: i64,
    #[serde(default)]
    created_utc: String,
}

#[derive(Debug, Deserialize)]
struct GitRef {
    #[serde(rename = "ref", default)]
    name: String,
}

#[derive(Debug, Deserialize)]
struct GitHubRelease {
    #[serde(default)]
    tag_name: Option<String>,
    #[serde(default)]
    html_url: Option<String>,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Option<Vec<GitHubAsset>>,
}

#[derive(Debug, Deserialize)]
struct GitHubAsset {
    #[serde(default)]
    name: String,
    #[serde(default)]
    browser_download_url: String,
    #[serde(default)]
    size: i64,
}

/// Where release metadata comes from. The real one is HTTPS; tests substitute fixtures.
pub trait Fetch {
    /// Status code and body of a GET.
    fn get(&self, url: &str) -> Result<(u32, Vec<u8>)>;
}

impl Fetch for http::Client {
    fn get(&self, url: &str) -> Result<(u32, Vec<u8>)> {
        self.get_bytes(url, Some("application/vnd.github+json"), SMALL_RESPONSE_LIMIT)
    }
}

/// The tags of this app's releases: names and commit ids only, a few hundred bytes, where the release list would
/// carry every release's notes and assets.
pub fn release_tags_api() -> String {
    format!("https://api.github.com/repos/{REPOSITORY_OWNER}/{REPOSITORY_NAME}/git/matching-refs/tags/{RELEASE_TAG_PREFIX}")
}

pub fn release_api(tag: &str) -> String {
    format!("https://api.github.com/repos/{REPOSITORY_OWNER}/{REPOSITORY_NAME}/releases/tags/{tag}")
}

/// The version a release tag names: 0.2.0.0 for `v0.2.0.0`.
pub fn tag_version(tag: &str) -> Option<Version> {
    tag.strip_prefix(RELEASE_TAG_PREFIX).filter(|rest| rest.starts_with(|c: char| c.is_ascii_digit())).and_then(Version::parse)
}

/// Finds this app's newest published release and decides what, if anything, may be installed.
pub fn check_release(fetch: &dyn Fetch, current: Version, public_key_pem: &str) -> UpdateCheckResult {
    let fail = |message: String| UpdateCheckResult::error(current, message);
    // The body of a successful response; None for 404.
    let get = |url: &str| match fetch.get(url) {
        Ok((404, _)) => Ok(None),
        Ok((status, body)) if (200..300).contains(&status) => Ok(Some(body)),
        Ok((status, _)) => Err(format!("the release server answered with status {status}.")),
        Err(error) => Err(error.message),
    };

    let refs: Vec<GitRef> = match get(&release_tags_api()) {
        Ok(Some(body)) => match serde_json::from_slice(&body) {
            Ok(refs) => refs,
            Err(error) => return fail(error.to_string()),
        },
        Ok(None) => return UpdateCheckResult::not_found(current),
        Err(message) => return fail(message),
    };
    let mut tags: Vec<(Version, &str)> = refs
        .iter()
        .filter_map(|git_ref| {
            let tag = git_ref.name.strip_prefix("refs/tags/")?;
            Some((tag_version(tag)?, tag))
        })
        .collect();
    tags.sort_unstable_by_key(|tag| std::cmp::Reverse(tag.0));

    let mut found = None;
    for (version, tag) in tags.into_iter().take(RELEASE_LOOKUPS) {
        let release: GitHubRelease = match get(&release_api(tag)) {
            Ok(Some(body)) => match serde_json::from_slice(&body) {
                Ok(release) => release,
                Err(error) => return fail(error.to_string()),
            },
            // Tagged but not published yet.
            Ok(None) => continue,
            Err(message) => return fail(message),
        };
        if !release.draft && !release.prerelease && release.tag_name.as_deref() == Some(tag) {
            found = Some((version, tag.to_string(), release));
            break;
        }
    }
    let Some((latest, tag, release)) = found else {
        return UpdateCheckResult::not_found(current);
    };

    let assets = release.assets.unwrap_or_default();
    let select = |name: &str| assets.iter().find(|asset| asset.name.eq_ignore_ascii_case(name));
    let (setup, manifest_asset, signature_asset) =
        (select(SETUP_ASSET_NAME), select(MANIFEST_ASSET_NAME), select(MANIFEST_SIGNATURE_ASSET_NAME));

    let is_update_available = latest > current;
    let mut result = UpdateCheckResult {
        current_version: current,
        latest_version: Some(latest),
        is_update_available,
        can_download: false,
        release_url: release.html_url,
        download_url: None,
        asset_size_bytes: setup.map_or(0, |asset| asset.size),
        asset_sha256: None,
        message: format!("{PRODUCT_NAME} is up to date."),
        failed: false,
    };

    match (setup, manifest_asset, signature_asset) {
        (Some(setup), Some(manifest_asset), Some(signature_asset)) if is_update_available => {
            match trusted_manifest(fetch, manifest_asset, signature_asset, &tag, latest, setup, public_key_pem) {
                Ok(manifest) => {
                    result.asset_sha256 = Some(manifest.sha256.trim().to_lowercase());
                    result.download_url = Some(manifest.download_url);
                    result.asset_size_bytes = manifest.size_bytes;
                    result.can_download = true;
                    result.message = "Update available.".into();
                }
                // Fail closed: a newer release with untrusted metadata is reported, not offered.
                Err(reason) => result.message = format!("Update found, but manifest validation failed: {reason}."),
            }
        }
        _ if is_update_available => result.message = "Update found, but signed update assets are missing.".into(),
        _ => {}
    }
    result
}

fn trusted_manifest(
    fetch: &dyn Fetch,
    manifest_asset: &GitHubAsset,
    signature_asset: &GitHubAsset,
    release_tag: &str,
    release_version: Version,
    setup: &GitHubAsset,
    public_key_pem: &str,
) -> std::result::Result<UpdateManifest, String> {
    let download = |url: &str| match fetch.get(url) {
        Ok((status, body)) if (200..300).contains(&status) => Ok(body),
        Ok((status, _)) => Err(format!("the release server answered with status {status}")),
        Err(error) => Err(error.message),
    };
    let manifest_bytes = download(&manifest_asset.browser_download_url)?;
    let signature = download(&signature_asset.browser_download_url)?;
    // The signature is checked before a single manifest value is trusted.
    if !crypto::verify_manifest_signature(&manifest_bytes, &signature, public_key_pem) {
        return Err("manifest signature is invalid".into());
    }

    let manifest: UpdateManifest = serde_json::from_slice(&manifest_bytes).map_err(|_| "manifest is empty".to_string())?;
    validate_manifest(&manifest, release_tag, release_version, setup)?;
    Ok(manifest)
}

fn validate_manifest(
    manifest: &UpdateManifest,
    release_tag: &str,
    release_version: Version,
    setup: &GitHubAsset,
) -> std::result::Result<(), String> {
    if manifest.schema_version != 1 {
        return Err("manifest schema version is unsupported".into());
    }
    if manifest.tag != release_tag {
        return Err("manifest tag does not match release tag".into());
    }
    if Version::parse(&manifest.version) != Some(release_version) {
        return Err("manifest version does not match release version".into());
    }
    if manifest.asset_name != SETUP_ASSET_NAME {
        return Err("manifest asset name is invalid".into());
    }
    if manifest.size_bytes <= 0 || manifest.size_bytes != setup.size {
        return Err("manifest size does not match release asset".into());
    }
    if !is_sha256_hex(manifest.sha256.trim()) {
        return Err("manifest SHA-256 is invalid".into());
    }
    if !looks_like_timestamp(&manifest.created_utc) {
        return Err("manifest createdUtc is invalid".into());
    }
    if manifest.download_url != setup.browser_download_url || !is_expected_download_url(&manifest.download_url, release_tag) {
        return Err("manifest download URL is invalid".into());
    }
    Ok(())
}

fn is_sha256_hex(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// The installer must come from this project's own release, over HTTPS.
fn is_expected_download_url(url: &str, release_tag: &str) -> bool {
    let expected = format!("github.com/{REPOSITORY_OWNER}/{REPOSITORY_NAME}/releases/download/{release_tag}/{SETUP_ASSET_NAME}");
    let Some(rest) = url.get(..8).filter(|scheme| scheme.eq_ignore_ascii_case("https://")).map(|_| &url[8..]) else {
        return false;
    };
    match rest.split_once('/') {
        Some((host, path)) => {
            host.eq_ignore_ascii_case("github.com") && expected.split_once('/').is_some_and(|(_, expected_path)| path == expected_path)
        }
        None => false,
    }
}

/// Accepts ISO 8601 date-times such as `2026-06-29T00:00:00.0000000Z`.
fn looks_like_timestamp(text: &str) -> bool {
    let bytes = text.trim().as_bytes();
    let digits = |range: std::ops::Range<usize>| bytes.get(range).is_some_and(|part| part.iter().all(u8::is_ascii_digit));
    let is = |index: usize, expected: &[u8]| bytes.get(index).is_some_and(|byte| expected.contains(byte));
    if !(digits(0..4)
        && is(4, b"-")
        && digits(5..7)
        && is(7, b"-")
        && digits(8..10)
        && is(10, b"Tt ")
        && digits(11..13)
        && is(13, b":")
        && digits(14..16))
    {
        return false;
    }

    let number = |range: std::ops::Range<usize>| {
        std::str::from_utf8(&bytes[range]).ok().and_then(|part| part.parse::<u32>().ok()).unwrap_or(u32::MAX)
    };
    if !(1..=12).contains(&number(5..7)) || !(1..=31).contains(&number(8..10)) || number(11..13) > 23 || number(14..16) > 59 {
        return false;
    }

    // Optional seconds, fraction and zone.
    let mut index = 16;
    if is(index, b":") {
        if !digits(index + 1..index + 3) || number(index + 1..index + 3) > 59 {
            return false;
        }
        index += 3;
        if is(index, b".") {
            index += 1;
            let start = index;
            while is(index, b"0123456789") {
                index += 1;
            }
            if index == start {
                return false;
            }
        }
    }
    match &bytes[index.min(bytes.len())..] {
        [] | [b'Z' | b'z'] => true,
        [b'+' | b'-', zone @ ..] => {
            zone.len() == 5 && zone[2] == b':' && zone[..2].iter().chain(&zone[3..]).all(u8::is_ascii_digit)
        }
        _ => false,
    }
}

#[derive(Default)]
struct State {
    checking: bool,
    downloading: bool,
    download_progress: f64,
    last_result: Option<Arc<UpdateCheckResult>>,
    last_check: Option<Instant>,
}

type StatusCallback = Box<dyn Fn() + Send + Sync>;

/// Owns the update state; the app only shows it. Checks and downloads block, so they run on threads of their own
/// and the callback tells the UI thread something changed.
pub struct UpdateService {
    current_version: Version,
    state: Mutex<State>,
    on_status_changed: Mutex<Option<StatusCallback>>,
}

impl UpdateService {
    pub fn new(current_version: Version) -> Self {
        Self { current_version, state: Mutex::new(State::default()), on_status_changed: Mutex::new(None) }
    }

    pub fn last_result(&self) -> Option<Arc<UpdateCheckResult>> {
        self.state.lock().ok().and_then(|state| state.last_result.clone())
    }

    fn user_agent(&self) -> String {
        format!("{PRODUCT_NAME}/{}", self.current_version)
    }

    fn notify(&self) {
        if let Ok(callback) = self.on_status_changed.lock() {
            if let Some(callback) = callback.as_ref() {
                callback();
            }
        }
    }

    fn update_state(&self, change: impl FnOnce(&mut State)) {
        if let Ok(mut state) = self.state.lock() {
            change(&mut state);
        }
        self.notify();
    }

    /// Checks GitHub for the latest release. Only one check runs at a time: a second call while one is in flight
    /// returns `None` and the first one's result arrives as usual.
    pub fn check(&self) -> Option<Arc<UpdateCheckResult>> {
        {
            let mut state = self.state.lock().ok()?;
            if state.checking || state.downloading {
                return None;
            }
            state.checking = true;
        }
        self.notify();

        let result = Arc::new(match http::Client::new(&self.user_agent()) {
            Ok(client) => check_release(&client, self.current_version, PUBLIC_KEY_PEM),
            Err(error) => UpdateCheckResult::error(self.current_version, error.message),
        });
        self.update_state(|state| {
            state.checking = false;
            state.last_check = Some(Instant::now());
            // A failed check (offline) says nothing about an update found before: that stays to be installed.
            if !(result.failed && state.last_result.as_ref().is_some_and(|r| r.can_download)) {
                state.last_result = Some(Arc::clone(&result));
            }
        });
        Some(result)
    }

    /// A development aid (SEARCHFORM_FAKE_UPDATE=9.9.9.9): an update "found", to look at how it is shown. Nothing
    /// can be downloaded for it, so Install fails safely with a message.
    pub fn pretend_update(&self, version: Version) {
        let mut result = UpdateCheckResult::without_release(self.current_version, "A pretend update".into(), false);
        result.latest_version = Some(version);
        result.is_update_available = true;
        result.can_download = true;
        self.update_state(|state| {
            state.last_check = Some(Instant::now());
            state.last_result = Some(Arc::new(result));
        });
    }

    /// Downloads the newer installer found by the last check, into `dir`.
    pub fn download_latest(&self, dir: &Path) -> Result<PathBuf> {
        let result = self.last_result().ok_or_else(|| Error::msg("Check for updates before downloading."))?;
        if !result.can_download || result.download_url.is_none() {
            return Err(Error::msg("No downloadable update is available."));
        }
        let (Some(url), Some(expected_hash)) = (result.download_url.as_deref(), result.asset_sha256.as_deref()) else {
            return Err(Error::msg("Update metadata is incomplete."));
        };
        if expected_hash.trim().is_empty() || result.asset_size_bytes <= 0 {
            return Err(Error::msg("Update metadata is incomplete."));
        }

        self.update_state(|state| {
            state.downloading = true;
            state.download_progress = 0.0;
        });
        let outcome = self.download_verified(dir, url, expected_hash, result.asset_size_bytes as u64);
        self.update_state(|state| {
            state.downloading = false;
            state.download_progress = if outcome.is_ok() { 100.0 } else { 0.0 };
        });
        outcome
    }

    fn download_verified(&self, dir: &Path, url: &str, expected_hash: &str, expected_size: u64) -> Result<PathBuf> {
        fs::create_dir_all(dir)?;
        let target = dir.join(SETUP_ASSET_NAME);
        let temporary = dir.join(format!("{SETUP_ASSET_NAME}.download"));
        let size_mismatch = || Error::msg("Downloaded update size does not match the signed manifest.");

        let attempt = (|| {
            let client = http::Client::new(&self.user_agent())?;
            let mut file = fs::File::create(&temporary)?;
            let mut hasher = crypto::Sha256::new().ok_or_else(|| Error::msg("SHA-256 is unavailable."))?;
            let mut received = 0u64;
            let total = std::cell::Cell::new(None);
            client.get(
                url,
                None,
                &mut |head| {
                    if !(200..300).contains(&head.status) {
                        return Err(Error::msg(format!("The download server answered with status {}.", head.status)));
                    }
                    // A wrong length means a wrong file; stop before downloading it.
                    if head.content_length.is_some_and(|length| length > 0 && length != expected_size) {
                        return Err(size_mismatch());
                    }
                    total.set(head.content_length.filter(|length| *length > 0));
                    Ok(())
                },
                &mut |chunk| {
                    file.write_all(chunk)?;
                    hasher.update(chunk);
                    received += chunk.len() as u64;
                    if received > expected_size {
                        return Err(size_mismatch());
                    }
                    if let Some(total) = total.get() {
                        self.set_download_progress(received as f64 / total as f64 * 100.0);
                    }
                    Ok(())
                },
            )?;
            file.sync_all()?;
            drop(file);

            if received != expected_size {
                return Err(size_mismatch());
            }
            let hash = hasher.finish().map(|digest| crypto::hex(&digest)).unwrap_or_default();
            if !hash.eq_ignore_ascii_case(expected_hash.trim()) {
                return Err(Error::msg("Downloaded update hash does not match the signed manifest."));
            }
            // Only a fully verified file gets the real name.
            fs::rename(&temporary, &target)?;
            Ok(target.clone())
        })();

        if attempt.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        attempt
    }

    fn set_download_progress(&self, progress: f64) {
        let changed = self.state.lock().is_ok_and(|mut state| {
            if (state.download_progress - progress).abs() < 1.0 {
                return false;
            }
            state.download_progress = progress;
            true
        });
        if changed {
            self.notify();
        }
    }

    /// Verifies the downloaded installer once more, just before it runs.
    pub fn verify_downloaded(&self, setup_path: &Path) -> Result<()> {
        if !setup_path.is_file() {
            return Err(Error::msg("Downloaded update file was not found."));
        }
        let result = self.last_result().ok_or_else(|| Error::msg("Check for updates before installing."))?;
        let Some(expected_hash) =
            result.asset_sha256.as_deref().filter(|hash| !hash.trim().is_empty() && result.asset_size_bytes > 0)
        else {
            return Err(Error::msg("Update metadata is incomplete."));
        };
        if fs::metadata(setup_path)?.len() != result.asset_size_bytes as u64 {
            return Err(Error::msg("Downloaded update size does not match the signed manifest."));
        }
        let hash = crypto::hex(&crypto::sha256_file(setup_path)?);
        if !hash.eq_ignore_ascii_case(expected_hash.trim()) {
            return Err(Error::msg("Downloaded update hash does not match the signed manifest."));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashMap;

    const SETUP_URL: &str = "https://github.com/rockenrooster/SearchForm/releases/download/v9.9.9.9/SearchForm-Setup.exe";
    const MANIFEST_URL: &str = "https://example.invalid/manifest.json";
    const SIGNATURE_URL: &str = "https://example.invalid/manifest.sig";
    const SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    type Response = (String, (u32, Vec<u8>));

    #[derive(Default)]
    struct FakeServer {
        responses: HashMap<String, (u32, Vec<u8>)>,
        requests: RefCell<Vec<String>>,
    }

    impl FakeServer {
        fn new(responses: impl IntoIterator<Item = Response>) -> Self {
            Self { responses: responses.into_iter().collect(), requests: RefCell::default() }
        }
    }

    impl Fetch for FakeServer {
        fn get(&self, url: &str) -> Result<(u32, Vec<u8>)> {
            self.requests.borrow_mut().push(url.to_string());
            self.responses.get(url).cloned().ok_or_else(|| Error::msg("offline"))
        }
    }

    /// What GitHub answers for `git/matching-refs/tags/v`.
    fn tags_json(tags: &[&str]) -> String {
        let refs: Vec<String> = tags
            .iter()
            .map(|tag| {
                format!(
                    r#"{{"ref":"refs/tags/{tag}","node_id":"REF_x","url":"https://api.github.com/repos/o/r/git/refs/tags/{tag}","object":{{"sha":"0123","type":"commit","url":"https://api.github.com/x"}}}}"#
                )
            })
            .collect();
        format!("[{}]", refs.join(","))
    }

    fn release_json(tag: &str, prerelease: bool, assets: &[String]) -> String {
        format!(
            r#"{{"tag_name":"{tag}","html_url":"https://github.com/x/y/releases/tag/{tag}","draft":false,"prerelease":{prerelease},"assets":[{}],"extra":true}}"#,
            assets.join(",")
        )
    }

    struct Release {
        key: crypto::TestKey,
        tag: &'static str,
        manifest: String,
        setup_size: i64,
        include_signature: bool,
        signature_over: Option<Vec<u8>>,
    }

    impl Release {
        fn new() -> Self {
            Self {
                key: crypto::TestKey::generate(2048).expect("key"),
                tag: "v9.9.9.9",
                manifest: Self::manifest_json("9.9.9.9", "v9.9.9.9", SETUP_URL, SHA, 1000),
                setup_size: 1000,
                include_signature: true,
                signature_over: None,
            }
        }

        fn manifest_json(version: &str, tag: &str, url: &str, sha: &str, size: i64) -> String {
            format!(
                r#"{{"schemaVersion":1,"version":"{version}","tag":"{tag}","assetName":"SearchForm-Setup.exe","downloadUrl":"{url}","sha256":"{sha}","sizeBytes":{size},"createdUtc":"2026-06-29T00:00:00.0000000Z"}}"#
            )
        }

        fn pem(&self) -> String {
            crypto::encode_public_key_pem(&self.key.public_key().expect("public key"))
        }

        fn responses(&self) -> Vec<Response> {
            let mut assets = vec![format!(
                r#"{{"name":"SearchForm-Setup.exe","browser_download_url":"{SETUP_URL}","size":{}}}"#,
                self.setup_size
            )];
            assets.push(format!(
                r#"{{"name":"SearchForm-Setup.exe.manifest.json","browser_download_url":"{MANIFEST_URL}","size":300}}"#
            ));
            if self.include_signature {
                assets.push(format!(
                    r#"{{"name":"SearchForm-Setup.exe.manifest.sig","browser_download_url":"{SIGNATURE_URL}","size":256}}"#
                ));
            }
            let signed = self.signature_over.clone().unwrap_or_else(|| self.manifest.clone().into_bytes());
            vec![
                (release_tags_api(), (200, tags_json(&[self.tag]).into_bytes())),
                (release_api(self.tag), (200, release_json(self.tag, false, &assets).into_bytes())),
                (MANIFEST_URL.to_string(), (200, self.manifest.clone().into_bytes())),
                (SIGNATURE_URL.to_string(), (200, self.key.sign(&signed).expect("signature"))),
            ]
        }

        fn server(&self) -> FakeServer {
            FakeServer::new(self.responses())
        }

        fn check(&self, current: &str) -> UpdateCheckResult {
            check_release(&self.server(), Version::parse(current).expect("version"), &self.pem())
        }
    }

    #[test]
    fn release_tags_name_versions() {
        assert_eq!(tag_version("v0.2.0.0"), Some(Version([0, 2, 0, 0])));
        assert_eq!(tag_version("v0.10.1"), Some(Version([0, 10, 1, 0])));
        assert_eq!(tag_version("vv0.2.0.0"), None);
        assert_eq!(tag_version("v0.2.0.0-beta"), None);
        assert_eq!(tag_version("vnext"), None);
        assert_eq!(tag_version("rust-0.2.0.0"), None);
    }

    #[test]
    fn the_newest_published_release_is_used() {
        let release = Release::new();
        let mut responses = release.responses();
        // 11 is tagged but not published yet, 10 is a prerelease, 1.0 is older, "next" is no version.
        responses[0] =
            (release_tags_api(), (200, tags_json(&["v1.0.0.0", "v10.0.0.0", "v9.9.9.9", "vnext", "v11.0.0.0"]).into_bytes()));
        responses.push((release_api("v11.0.0.0"), (404, b"{}".to_vec())));
        responses.push((release_api("v10.0.0.0"), (200, release_json("v10.0.0.0", true, &[]).into_bytes())));
        let server = FakeServer::new(responses);

        let result = check_release(&server, Version([0, 2, 0, 0]), &release.pem());
        assert!(result.can_download, "{}", result.message);
        assert_eq!(result.latest_version, Some(Version([9, 9, 9, 9])));
        let requests = server.requests.borrow();
        assert_eq!(
            requests[..4].to_vec(),
            vec![release_tags_api(), release_api("v11.0.0.0"), release_api("v10.0.0.0"), release_api("v9.9.9.9")]
        );
    }

    #[test]
    fn only_the_newest_few_tags_are_looked_up() {
        let tags = ["v5.0.0.0", "v4.0.0.0", "v3.0.0.0", "v2.0.0.0"];
        let mut responses = vec![(release_tags_api(), (200, tags_json(&tags).into_bytes()))];
        responses.extend(tags.iter().map(|tag| (release_api(tag), (404, Vec::new()))));
        let server = FakeServer::new(responses);

        let result = check_release(&server, Version([0, 2, 0, 0]), PUBLIC_KEY_PEM);
        assert_eq!(result.message, "No SearchForm release was found.");
        assert_eq!(server.requests.borrow().len(), 1 + RELEASE_LOOKUPS);
    }

    #[test]
    fn versions_parse_like_release_tags() {
        assert_eq!(Version::parse("v0.1.0.46"), Some(Version([0, 1, 0, 46])));
        assert_eq!(Version::parse("1.2"), Some(Version([1, 2, 0, 0])));
        assert_eq!(Version::parse(" V2.0.1 "), Some(Version([2, 0, 1, 0])));
        assert_eq!(Version::parse("1"), None);
        assert_eq!(Version::parse("1.2.3.4.5"), None);
        assert_eq!(Version::parse("1.x"), None);
        assert!(Version::parse("0.2.0.0") > Version::parse("0.1.0.46"));
        assert!(Version::parse("0.1.0.100") > Version::parse("0.1.0.46"));
        assert_eq!(Version([0, 2, 0, 0]).to_string(), "0.2.0.0");
        assert!(Version::parse(crate::VERSION).is_some(), "VERSION parses");
    }

    #[test]
    fn a_newer_signed_release_can_be_downloaded() {
        let result = Release::new().check("0.2.0.0");
        assert!(result.is_update_available && result.can_download);
        assert_eq!(result.message, "Update available.");
        assert_eq!(result.download_url.as_deref(), Some(SETUP_URL));
        assert_eq!(result.asset_sha256.as_deref(), Some(SHA));
        assert_eq!(result.asset_size_bytes, 1000);
    }

    #[test]
    fn the_current_or_an_older_release_is_not_an_update() {
        let result = Release::new().check("9.9.9.9");
        assert!(!result.is_update_available && !result.can_download && !result.failed);
        assert_eq!(result.message, "SearchForm is up to date.");
        let newer = Release::new().check("10.0");
        assert!(!newer.is_update_available && !newer.can_download);
    }

    #[test]
    fn untrusted_metadata_is_reported_but_never_offered() {
        let rejected = |release: Release, reason: &str| {
            let result = release.check("0.2.0.0");
            assert!(result.is_update_available, "{reason}");
            assert!(!result.can_download && result.download_url.is_none() && result.asset_sha256.is_none(), "{reason}");
            assert_eq!(result.message, format!("Update found, but manifest validation failed: {reason}."));
        };

        // Signed by someone else.
        let mut release = Release::new();
        let server = release.server();
        let other_key =
            crypto::encode_public_key_pem(&crypto::TestKey::generate(2048).expect("key").public_key().expect("public"));
        let result = check_release(&server, Version([0, 2, 0, 0]), &other_key);
        assert!(!result.can_download && result.message.contains("manifest signature is invalid"));

        // Manifest altered after signing.
        release.signature_over = Some(b"something else".to_vec());
        rejected(release, "manifest signature is invalid");

        let mut release = Release::new();
        release.manifest = Release::manifest_json("9.9.9.9", "v9.9.9.8", SETUP_URL, SHA, 1000);
        rejected(release, "manifest tag does not match release tag");

        let mut release = Release::new();
        release.manifest = Release::manifest_json("9.9.9.8", "v9.9.9.9", SETUP_URL, SHA, 1000);
        rejected(release, "manifest version does not match release version");

        let mut release = Release::new();
        release.manifest = Release::manifest_json("9.9.9.9", "v9.9.9.9", SETUP_URL, SHA, 999);
        rejected(release, "manifest size does not match release asset");

        let mut release = Release::new();
        release.manifest = Release::manifest_json("9.9.9.9", "v9.9.9.9", SETUP_URL, "not-a-hash", 1000);
        rejected(release, "manifest SHA-256 is invalid");

        let mut release = Release::new();
        let elsewhere = "https://evil.example/SearchForm-Setup.exe";
        release.manifest = Release::manifest_json("9.9.9.9", "v9.9.9.9", elsewhere, SHA, 1000);
        rejected(release, "manifest download URL is invalid");

        // No signature at all.
        let mut release = Release::new();
        release.include_signature = false;
        let result = release.check("0.2.0.0");
        assert!(!result.can_download);
        assert_eq!(result.message, "Update found, but signed update assets are missing.");
    }

    #[test]
    fn being_offline_is_a_failed_check_not_an_update() {
        let result = check_release(&FakeServer::default(), Version([0, 2, 0, 0]), PUBLIC_KEY_PEM);
        assert!(result.failed && !result.can_download && result.message == "offline");
    }

    #[test]
    fn download_urls_must_be_this_projects_release() {
        assert!(is_expected_download_url(SETUP_URL, "v9.9.9.9"));
        assert!(!is_expected_download_url(&SETUP_URL.replace("https", "http"), "v9.9.9.9"));
        assert!(!is_expected_download_url(SETUP_URL, "v9.9.9.8"));
        assert!(!is_expected_download_url(&SETUP_URL.replace("rockenrooster", "someone"), "v9.9.9.9"));
        assert!(looks_like_timestamp("2026-12-11T21:00:00.1234567Z") && !looks_like_timestamp("yesterday"));
    }
}
