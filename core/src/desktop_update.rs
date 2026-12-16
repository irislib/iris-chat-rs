use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};

use anyhow::{anyhow, Context, Result};
use hashtree_updater::{
    DownloadCallback, DownloadEvent, DownloadOptions, UpdateAsset, UpdateCheck, UpdateManifest,
    UpdateRef, UpdateTarget,
};
use serde::Deserialize;

use crate::update_announcements::{
    build_cached_update_downloader, check_secure_update, secure_update_ref, AvailableUpdateResolver,
};

mod flow;
mod install;
mod store;
mod view;
pub use flow::*;
pub use view::*;

// Keep the signed, content-addressed selection offered to the user. Installing
// it must not depend on discovering the same release a second time.
static VERIFIED_APP_UPDATE: OnceLock<
    Mutex<Option<(UpdateRef, AvailableUpdateResolver, UpdateCheck)>>,
> = OnceLock::new();

pub(super) fn cached_haps_release_id() -> Option<String> {
    let reference = secure_update_ref().ok()?;
    let guard = VERIFIED_APP_UPDATE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .ok()?;
    guard
        .as_ref()
        .filter(|(key, _, _)| key == &reference)
        .and_then(|(_, _, check)| hashtree_updater::haps_release_event_id(check))
        .map(str::to_owned)
}

const HTREE_MANIFEST_URL: &str = "https://upload.iris.to/npub1xdhnr9mrv47kkrn95k6cwecearydeh8e895990n3acntwvmgk2dsdeeycm/releases%2Firis-chat-rs/latest/release.json";
const UPDATE_CONNECT_TIMEOUT_SECS: &str = "4";
const UPDATE_MANIFEST_TIMEOUT_SECS: &str = "8";
const UPDATE_DOWNLOAD_TIMEOUT_SECS: &str = "180";
/// Hashtree stores files in 2 MiB chunks. Smaller progress reads would fetch
/// each chunk several times.
const UPDATE_PROGRESS_CHUNK: u64 = 2 * 1024 * 1024;
const UPDATE_USER_AGENT: &str = "iris-chat-updater";
const SECURE_SOURCE_NAME: &str = "hashtree-nostr-blossom";
const MANIFEST_URL_ENV: &str = "IRIS_UPDATE_MANIFEST_URL";
const MANIFEST_SOURCE_NAME: &str = "hashtree-release-json";

#[derive(uniffi::Record, Clone, Debug, PartialEq, Eq)]
pub struct IrisDesktopUpdateResult {
    pub ok: bool,
    pub error: Option<String>,
    pub available: bool,
    pub current_version: String,
    pub latest_version: String,
    pub tag: String,
    pub asset: String,
    pub source: String,
    pub verified: bool,
    pub url: Option<String>,
    pub path: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
enum UpdateSource {
    Auto,
    Hashtree,
    Manifest,
}

/// Options the in-app updater passes through one check or download.
#[derive(Clone, Default)]
pub(crate) struct UpdateRun {
    /// Release manifest to use instead of signed discovery (tests, overrides).
    pub(crate) manifest_url: Option<String>,
    pub(crate) on_event: Option<DownloadCallback>,
}

impl UpdateRun {
    fn manifest_override(&self) -> Option<String> {
        self.manifest_url
            .clone()
            .or_else(|| std::env::var(MANIFEST_URL_ENV).ok())
            .filter(|value| !value.trim().is_empty())
    }
}

#[derive(Debug)]
enum UpdateOperation {
    Check,
    Download { download_dir: Option<PathBuf> },
}

#[derive(Debug, Deserialize)]
struct ReleaseManifest {
    #[serde(alias = "tag_name")]
    tag: String,
    assets: Vec<ReleaseAsset>,
}

#[derive(Clone, Debug, Deserialize)]
struct ReleaseAsset {
    name: String,
    #[serde(alias = "browser_download_url")]
    path: String,
}

struct SelectedManifestAsset {
    manifest: ReleaseManifest,
    asset: Option<ReleaseAsset>,
    asset_url: Option<String>,
    update_available: bool,
}

impl IrisDesktopUpdateResult {
    fn error(message: String) -> Self {
        Self {
            ok: false,
            error: Some(message),
            available: false,
            current_version: current_version().to_string(),
            latest_version: String::new(),
            tag: String::new(),
            asset: String::new(),
            source: String::new(),
            verified: false,
            url: None,
            path: None,
        }
    }

    fn from_error(error: anyhow::Error) -> Self {
        Self::error(format!("{error:#}"))
    }
}

#[uniffi::export]
pub fn iris_desktop_update_check() -> IrisDesktopUpdateResult {
    crate::ffi_or(
        "iris_desktop_update_check",
        IrisDesktopUpdateResult::error("Update check failed".to_string()),
        || match run_app_update(
            UpdateOperation::Check,
            UpdateSource::Auto,
            &UpdateRun::default(),
        ) {
            Ok(result) => result,
            Err(error) => IrisDesktopUpdateResult::from_error(error),
        },
    )
}

#[uniffi::export]
pub fn iris_desktop_update_download(download_dir: Option<String>) -> IrisDesktopUpdateResult {
    crate::ffi_or(
        "iris_desktop_update_download",
        IrisDesktopUpdateResult::error("Update download failed".to_string()),
        || {
            let download_dir = download_dir
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from);
            match run_app_update(
                UpdateOperation::Download { download_dir },
                UpdateSource::Auto,
                &UpdateRun::default(),
            ) {
                Ok(result) => result,
                Err(error) => IrisDesktopUpdateResult::from_error(error),
            }
        },
    )
}

fn run_app_update(
    operation: UpdateOperation,
    source: UpdateSource,
    run: &UpdateRun,
) -> Result<IrisDesktopUpdateResult> {
    let manifest_override = run.manifest_override();
    if update_source_uses_secure_hashtree(source, manifest_override.as_deref()) {
        run_secure_update(operation, run.on_event.clone())
    } else {
        let url = manifest_override.unwrap_or_else(|| HTREE_MANIFEST_URL.to_string());
        run_manifest_update(operation, &url, run.on_event.as_ref())
    }
}

fn update_source_uses_secure_hashtree(
    source: UpdateSource,
    manifest_override: Option<&str>,
) -> bool {
    match source {
        UpdateSource::Hashtree => true,
        UpdateSource::Manifest => false,
        UpdateSource::Auto => manifest_override
            .filter(|value| !value.trim().is_empty())
            .is_none(),
    }
}

fn run_secure_update(
    operation: UpdateOperation,
    on_event: Option<DownloadCallback>,
) -> Result<IrisDesktopUpdateResult> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .context("failed to start update runtime")?;
    // Swift's cooperative executor can call this FFI on a 512 KiB stack.
    // Construct and poll the FIPS bootstrap future on a Tokio worker; the
    // caller only waits on the small join handle. Boxing keeps the outer
    // future small while the inner future is constructed on the worker.
    let task =
        runtime.spawn(async move { Box::pin(run_secure_update_async(operation, on_event)).await });
    runtime
        .block_on(task)
        .context("update runtime task failed")?
}

async fn run_secure_update_async(
    operation: UpdateOperation,
    on_event: Option<DownloadCallback>,
) -> Result<IrisDesktopUpdateResult> {
    let reference = secure_update_ref()?;
    let cached = VERIFIED_APP_UPDATE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .map_err(|_| anyhow!("update selection lock poisoned"))?
        .as_ref()
        .filter(|(key, _, _)| key == &reference)
        .map(|(_, resolver, check)| (resolver.clone(), check.clone()));
    let (updater, mut check) = if let Some((resolver, check)) =
        cached.filter(|_| matches!(operation, UpdateOperation::Download { .. }))
    {
        let updater = build_cached_update_downloader(resolver)?;
        (updater, check)
    } else {
        check_secure_update(
            current_version().to_string(),
            UpdateTarget::new(current_target()),
        )
        .await
        .context("failed to resolve signed release")?
    };
    let asset = preferred_secure_app_asset(&check.manifest);
    let tag = display_manifest_tag(&check.manifest);
    let available = version_is_newer(&tag, current_version());

    match operation {
        UpdateOperation::Check => {
            *VERIFIED_APP_UPDATE
                .get_or_init(|| Mutex::new(None))
                .lock()
                .map_err(|_| anyhow!("update selection lock poisoned"))? =
                asset.as_ref().map(|asset| {
                    check.asset = Some(asset.clone());
                    (reference, updater.resolver().clone(), check.clone())
                });
            Ok(update_result(
                available,
                &tag,
                asset.as_ref().map_or("", |asset| asset.name.as_str()),
                SECURE_SOURCE_NAME,
                true,
                None,
                None,
            ))
        }
        UpdateOperation::Download { download_dir } => {
            let asset = asset.ok_or_else(|| {
                anyhow!("release {} has no app update for {}", tag, current_target())
            })?;
            check.asset = Some(asset.clone());
            *VERIFIED_APP_UPDATE
                .get_or_init(|| Mutex::new(None))
                .lock()
                .map_err(|_| anyhow!("update selection lock poisoned"))? =
                Some((reference, updater.resolver().clone(), check.clone()));
            let temp_dir = create_temp_dir("iris-update")?;
            let destination =
                selected_download_path(download_dir.as_deref(), &asset.name, &temp_dir)?;
            let downloaded = updater
                .download(
                    &check,
                    DownloadOptions {
                        progress_chunk: Some(UPDATE_PROGRESS_CHUNK),
                        ..DownloadOptions::default()
                    },
                    on_event,
                )
                .await
                .with_context(|| format!("failed to download verified update {}", asset.name))?;
            write_downloaded_asset(&destination, &downloaded.bytes)?;
            Ok(update_result(
                available,
                &tag,
                &asset.name,
                SECURE_SOURCE_NAME,
                true,
                None,
                Some(&destination),
            ))
        }
    }
}

fn run_manifest_update(
    operation: UpdateOperation,
    manifest_url: &str,
    on_event: Option<&DownloadCallback>,
) -> Result<IrisDesktopUpdateResult> {
    let selection = manifest_selection(manifest_url)?;
    match operation {
        UpdateOperation::Check => Ok(update_result(
            selection.update_available,
            &selection.manifest.tag,
            selection
                .asset
                .as_ref()
                .map_or("", |asset| asset.name.as_str()),
            MANIFEST_SOURCE_NAME,
            false,
            selection.asset_url.as_deref(),
            None,
        )),
        UpdateOperation::Download { download_dir } => {
            let (Some(asset), Some(asset_url)) = (&selection.asset, &selection.asset_url) else {
                return Err(anyhow!(
                    "release {} has no app update for {}",
                    selection.manifest.tag,
                    current_target()
                ));
            };
            let temp_dir = create_temp_dir("iris-update")?;
            let destination =
                selected_download_path(download_dir.as_deref(), &asset.name, &temp_dir)?;
            download_asset(asset_url, &destination, on_event)?;
            Ok(update_result(
                selection.update_available,
                &selection.manifest.tag,
                &asset.name,
                MANIFEST_SOURCE_NAME,
                false,
                Some(asset_url),
                Some(&destination),
            ))
        }
    }
}

fn update_result(
    available: bool,
    tag: &str,
    asset: &str,
    source: &'static str,
    verified: bool,
    url: Option<&str>,
    path: Option<&Path>,
) -> IrisDesktopUpdateResult {
    IrisDesktopUpdateResult {
        ok: true,
        error: None,
        available,
        current_version: current_version().to_string(),
        latest_version: tag.trim_start_matches(['v', 'V']).to_string(),
        tag: tag.to_string(),
        asset: asset.to_string(),
        source: source.to_string(),
        verified,
        url: url.map(ToOwned::to_owned),
        path: path.map(|value| value.display().to_string()),
    }
}

fn manifest_selection(manifest_url: &str) -> Result<SelectedManifestAsset> {
    let manifest = fetch_manifest(manifest_url)?;
    let asset = preferred_app_asset(&manifest.assets);
    let asset_url = asset
        .as_ref()
        .map(|asset| manifest_asset_url(manifest_url, &asset.path));
    let update_available = version_is_newer(&manifest.tag, current_version());
    Ok(SelectedManifestAsset {
        manifest,
        asset,
        asset_url,
        update_available,
    })
}

fn fetch_manifest(url: &str) -> Result<ReleaseManifest> {
    let bytes = read_url(url, UPDATE_MANIFEST_TIMEOUT_SECS)
        .with_context(|| format!("failed to fetch release manifest from {url}"))?;
    serde_json::from_slice(&bytes).context("failed to parse release manifest")
}

fn preferred_app_asset(assets: &[ReleaseAsset]) -> Option<ReleaseAsset> {
    for suffix in app_asset_suffixes_for_current_target() {
        if let Some(asset) = assets
            .iter()
            .find(|asset| asset.name.to_ascii_lowercase().ends_with(suffix))
        {
            return Some(asset.clone());
        }
    }
    None
}

fn preferred_secure_app_asset(manifest: &UpdateManifest) -> Option<UpdateAsset> {
    for suffix in app_asset_suffixes_for_current_target() {
        if let Some(asset) = manifest
            .assets
            .iter()
            .find(|asset| asset.name.to_ascii_lowercase().ends_with(suffix))
        {
            return Some(asset.clone());
        }
    }
    None
}

fn app_asset_suffixes_for_current_target() -> &'static [&'static str] {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        &[
            "-macos-arm64.app.tar.gz",
            "-macos-arm64.dmg",
            "-macos-arm64.zip",
        ]
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        &["-linux-x64.deb", "-linux-x64.tar.gz"]
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        &["-linux-arm64.deb", "-linux-arm64.tar.gz"]
    }
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        &["-windows-x64-setup.exe"]
    }
    #[cfg(not(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "aarch64"),
        all(target_os = "windows", target_arch = "x86_64"),
    )))]
    {
        &[]
    }
}

#[cfg(test)]
fn app_asset_name_matches_current_target(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    app_asset_suffixes_for_current_target()
        .iter()
        .any(|suffix| lower.ends_with(suffix))
}

fn display_manifest_tag(manifest: &UpdateManifest) -> String {
    manifest
        .tag
        .clone()
        .filter(|tag| !tag.trim().is_empty())
        .unwrap_or_else(|| format!("v{}", manifest.effective_version()))
}

fn current_target() -> &'static str {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        "aarch64-apple-darwin"
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        "x86_64-apple-darwin"
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        "x86_64-unknown-linux-gnu"
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        "aarch64-unknown-linux-gnu"
    }
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        "x86_64-pc-windows-msvc"
    }
    #[cfg(not(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "macos", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "aarch64"),
        all(target_os = "windows", target_arch = "x86_64"),
    )))]
    {
        "unsupported"
    }
}

fn manifest_asset_url(manifest_url: &str, path: &str) -> String {
    if path.starts_with("http://") || path.starts_with("https://") || path.starts_with("file://") {
        return path.to_string();
    }
    if Path::new(path).is_absolute() {
        return url::Url::from_file_path(path)
            .map(|url| url.to_string())
            .unwrap_or_else(|()| format!("file://{path}"));
    }
    let base = manifest_url
        .rsplit_once('/')
        .map(|(base, _)| base)
        .unwrap_or(manifest_url);
    format!("{}/{}", base, path.trim_start_matches('/'))
}

fn download_asset(
    url: &str,
    destination: &Path,
    on_event: Option<&DownloadCallback>,
) -> Result<()> {
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    if let Some(path) = local_file_url_path(url)? {
        return copy_with_progress(&path, destination, on_event).with_context(|| {
            format!(
                "failed to copy update from {} to {}",
                path.display(),
                destination.display()
            )
        });
    }
    let emit = |event| {
        if let Some(on_event) = on_event {
            on_event(event);
        }
    };
    emit(DownloadEvent::Started {
        content_length: None,
    });
    let output = curl_command(url, UPDATE_DOWNLOAD_TIMEOUT_SECS)?
        .arg("-o")
        .arg(destination)
        .arg("--")
        .arg(url)
        .output()
        .with_context(|| format!("failed to run curl for {url}"))?;
    if !output.status.success() {
        return Err(anyhow!(
            "{}",
            command_error("update download failed", &output)
        ));
    }
    let total = fs::metadata(destination).map_or(0, |meta| meta.len());
    emit(DownloadEvent::Finished { total });
    Ok(())
}

/// Copy a local release file in chunks so the shells can show progress.
fn copy_with_progress(
    source: &Path,
    destination: &Path,
    on_event: Option<&DownloadCallback>,
) -> Result<()> {
    use std::io::{BufRead, BufReader, Write};
    let emit = |event| {
        if let Some(on_event) = on_event {
            on_event(event);
        }
    };
    let input = fs::File::open(source)?;
    let length = input.metadata()?.len();
    emit(DownloadEvent::Started {
        content_length: (length > 0).then_some(length),
    });
    let mut output = fs::File::create(destination)?;
    let mut reader = BufReader::with_capacity(256 * 1024, input);
    let mut copied = 0u64;
    loop {
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() {
            break;
        }
        output.write_all(chunk)?;
        let read = chunk.len();
        reader.consume(read);
        copied += read as u64;
        emit(DownloadEvent::Progress {
            chunk_len: read as u64,
            downloaded: copied,
        });
    }
    output.flush()?;
    emit(DownloadEvent::Finished { total: copied });
    Ok(())
}

fn read_url(url: &str, max_time: &str) -> Result<Vec<u8>> {
    if let Some(path) = local_file_url_path(url)? {
        return fs::read(&path).with_context(|| format!("failed to read {}", path.display()));
    }
    let output = curl_command(url, max_time)?
        .arg("--")
        .arg(url)
        .output()
        .with_context(|| format!("failed to run curl for {url}"))?;
    if !output.status.success() {
        return Err(anyhow!("{}", command_error("update check failed", &output)));
    }
    Ok(output.stdout)
}

fn local_file_url_path(value: &str) -> Result<Option<PathBuf>> {
    if value.starts_with("file://") {
        let url = url::Url::parse(value).with_context(|| format!("invalid file URL: {value}"))?;
        return url
            .to_file_path()
            .map(Some)
            .map_err(|_| anyhow!("invalid file URL path: {value}"));
    }
    let path = Path::new(value);
    if path.is_absolute() {
        return Ok(Some(path.to_path_buf()));
    }
    Ok(None)
}

fn curl_command(url: &str, max_time: &str) -> Result<Command> {
    let parsed = url::Url::parse(url).with_context(|| format!("invalid update URL: {url}"))?;
    let allow_loopback_http = parsed.scheme() == "http"
        && match parsed.host() {
            Some(url::Host::Domain(h)) => h.eq_ignore_ascii_case("localhost"),
            Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
            Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
            None => false,
        };
    anyhow::ensure!(
        parsed.scheme() == "https" || allow_loopback_http,
        "update URL must use https://"
    );
    let mut command = Command::new("curl");
    command.args([
        "-fsSL",
        "--connect-timeout",
        UPDATE_CONNECT_TIMEOUT_SECS,
        "--max-time",
        max_time,
        "-H",
    ]);
    command.arg(format!("User-Agent: {UPDATE_USER_AGENT}"));
    if parsed.scheme() == "https" {
        command.args(["--proto", "=https", "--proto-redir", "=https", "--tlsv1.2"]);
    } else {
        command.args(["--proto", "=http", "--proto-redir", "=http"]);
    }
    Ok(command)
}

fn selected_download_path(
    download_dir: Option<&Path>,
    asset_name: &str,
    temp_dir: &Path,
) -> Result<PathBuf> {
    let file_name = safe_file_name(asset_name);
    let parent = download_dir
        .map(Path::to_path_buf)
        .or_else(|| {
            std::env::current_exe()
                .ok()
                .and_then(|path| path.parent().map(Path::to_path_buf))
        })
        .unwrap_or_else(|| temp_dir.to_path_buf());
    fs::create_dir_all(&parent)
        .with_context(|| format!("failed to create {}", parent.display()))?;
    Ok(parent.join(file_name))
}

fn write_downloaded_asset(destination: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    fs::write(destination, bytes).with_context(|| {
        format!(
            "failed to write verified update to {}",
            destination.display()
        )
    })
}

fn current_version() -> &'static str {
    crate::core::app_version_string()
}

fn create_temp_dir(prefix: &str) -> Result<PathBuf> {
    let base = std::env::temp_dir();
    for attempt in 0..128u32 {
        let path = base.join(format!(
            "{prefix}-{}-{}-{attempt}",
            std::process::id(),
            unix_timestamp()
        ));
        match fs::create_dir(&path) {
            Ok(()) => return Ok(path),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error).with_context(|| format!("failed to create {}", path.display()));
            }
        }
    }
    Err(anyhow!("failed to allocate temporary update directory"))
}

fn safe_file_name(name: &str) -> String {
    let value = name
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_') {
                ch
            } else {
                '_'
            }
        })
        .collect::<String>();
    if value.is_empty() {
        "iris-update".to_string()
    } else {
        value
    }
}

fn command_error(prefix: &str, output: &std::process::Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if !stderr.is_empty() {
        format!("{prefix}: {stderr}")
    } else if !stdout.is_empty() {
        format!("{prefix}: {stdout}")
    } else {
        format!("{prefix}: exit {}", output.status)
    }
}

fn version_is_newer(candidate: &str, current: &str) -> bool {
    if is_dev_placeholder_version(current) {
        return false;
    }
    let left = version_parts(candidate);
    let right = version_parts(current);
    for index in 0..left.len().max(right.len()) {
        let left_value = left.get(index).copied().unwrap_or_default();
        let right_value = right.get(index).copied().unwrap_or_default();
        if left_value != right_value {
            return left_value > right_value;
        }
    }
    false
}

fn is_dev_placeholder_version(value: &str) -> bool {
    version_parts(value)
        .first()
        .is_none_or(|major| *major < 2000)
}

fn version_parts(value: &str) -> Vec<u32> {
    value
        .trim_matches(|ch: char| ch == 'v' || ch == 'V' || ch.is_whitespace())
        .split(|ch: char| !ch.is_ascii_digit())
        .filter(|part| !part.is_empty())
        .map(|part| part.parse::<u32>().unwrap_or_default())
        .collect()
}

fn unix_timestamp() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn date_versions_skip_dev_placeholders() {
        assert!(version_is_newer("v2026.5.18.6", "2026.5.18.5"));
        assert!(version_is_newer("v2026.9.22.1", "2026.9.22"));
        assert!(version_is_newer("v2026.9.22.10", "2026.9.22.2"));
        assert!(!version_is_newer("v2026.9.22.1", "2026.9.22.1"));
        assert!(!version_is_newer("v2026.5.18.6", "0.1.30"));
    }

    #[test]
    fn update_failure_keeps_the_underlying_cause() {
        let error = anyhow!("unknown asset kind: aab").context("failed to resolve signed release");
        assert_eq!(
            IrisDesktopUpdateResult::from_error(error).error.as_deref(),
            Some("failed to resolve signed release: unknown asset kind: aab")
        );
    }

    #[test]
    fn relative_asset_urls_use_manifest_directory() {
        assert_eq!(
            manifest_asset_url(
                "https://example.invalid/releases/iris-chat-rs/latest/release.json",
                "assets/iris.tgz",
            ),
            "https://example.invalid/releases/iris-chat-rs/latest/assets/iris.tgz"
        );
    }

    #[test]
    fn app_assets_do_not_match_cli_archives() {
        assert!(!app_asset_name_matches_current_target(&format!(
            "iris-{}.tar.gz",
            current_target()
        )));
    }

    #[test]
    fn explicit_update_sources_override_manifest_environment() {
        assert!(!update_source_uses_secure_hashtree(
            UpdateSource::Auto,
            Some("file:///tmp/release.json"),
        ));
        assert!(update_source_uses_secure_hashtree(
            UpdateSource::Hashtree,
            Some("file:///tmp/release.json"),
        ));
        assert!(!update_source_uses_secure_hashtree(
            UpdateSource::Manifest,
            None,
        ));
        assert!(update_source_uses_secure_hashtree(
            UpdateSource::Auto,
            Some("  "),
        ));
    }
}

#[cfg(test)]
#[path = "desktop_update/view_tests.rs"]
mod view_tests;

#[cfg(test)]
#[path = "desktop_update_startup_tests.rs"]
mod startup_tests;
