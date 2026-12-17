use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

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

static DOWNLOAD_ATTEMPT_NONCE: AtomicU64 = AtomicU64::new(1);

pub(super) fn cached_haps_release_id_for_tag(tag: &str) -> Option<String> {
    let reference = secure_update_ref().ok()?;
    let guard = VERIFIED_APP_UPDATE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .ok()?;
    guard
        .as_ref()
        .filter(|(key, _, check)| {
            key == &reference && display_manifest_tag(&check.manifest) == tag
        })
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
    pub(crate) cancel: Option<Arc<AtomicBool>>,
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
        run_secure_update(operation, run.on_event.clone(), run.cancel.clone())
    } else {
        let url = manifest_override.unwrap_or_else(|| HTREE_MANIFEST_URL.to_string());
        run_manifest_update(operation, &url, run.on_event.as_ref(), run.cancel.as_deref())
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
    cancel: Option<Arc<AtomicBool>>,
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
    let task = runtime.spawn(async move {
        Box::pin(run_secure_update_async_with_cancel(
            operation, on_event, cancel,
        ))
        .await
    });
    runtime
        .block_on(task)
        .context("update runtime task failed")?
}

async fn wait_cancelled(cancel: Option<Arc<AtomicBool>>) {
    match cancel {
        Some(flag) => {
            while !flag.load(Ordering::Acquire) {
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
        }
        None => std::future::pending::<()>().await,
    }
}

#[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
async fn run_secure_update_async(
    operation: UpdateOperation,
    on_event: Option<DownloadCallback>,
) -> Result<IrisDesktopUpdateResult> {
    run_secure_update_async_with_cancel(operation, on_event, None).await
}

async fn run_secure_update_async_with_cancel(
    operation: UpdateOperation,
    on_event: Option<DownloadCallback>,
    cancel: Option<Arc<AtomicBool>>,
) -> Result<IrisDesktopUpdateResult> {
    if is_cancelled(cancel.as_deref()) {
        return Err(anyhow!("update cancelled"));
    }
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
        tokio::select! {
            resolved = check_secure_update(
                current_version().to_string(),
                UpdateTarget::new(current_target()),
            ) => resolved.context("failed to resolve signed release")?,
            () = wait_cancelled(cancel.clone()) => return Err(anyhow!("update check cancelled")),
        }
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
            let destination = selected_download_path(download_dir.as_deref(), &asset.name)?;
            let downloaded = tokio::select! {
                res = updater.download(
                    &check,
                    DownloadOptions {
                        progress_chunk: Some(UPDATE_PROGRESS_CHUNK),
                        ..DownloadOptions::default()
                    },
                    on_event,
                ) => res.with_context(|| format!("failed to download verified update {}", asset.name))?,
                () = wait_cancelled(cancel.clone()) => return Err(anyhow!("update download cancelled")),
            };
            if is_cancelled(cancel.as_deref()) {
                return Err(anyhow!("update download cancelled"));
            }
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
    cancel: Option<&AtomicBool>,
) -> Result<IrisDesktopUpdateResult> {
    let selection = manifest_selection(manifest_url, cancel)?;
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
            let destination = selected_download_path(download_dir.as_deref(), &asset.name)?;
            download_asset(asset_url, &destination, on_event, cancel)?;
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

fn manifest_selection(
    manifest_url: &str,
    cancel: Option<&AtomicBool>,
) -> Result<SelectedManifestAsset> {
    let manifest = fetch_manifest(manifest_url, cancel)?;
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

fn fetch_manifest(url: &str, cancel: Option<&AtomicBool>) -> Result<ReleaseManifest> {
    let bytes = read_url(url, UPDATE_MANIFEST_TIMEOUT_SECS, cancel)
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

pub(super) fn is_cancelled(cancel: Option<&AtomicBool>) -> bool {
    cancel.is_some_and(|flag| flag.load(Ordering::Acquire))
}

/// Spawn a subprocess with piped stdout/stderr and kill+reap it promptly if
/// `cancel` is triggered (e.g., on timeout) so abandoned attempts never race
/// subsequent retries.
pub(super) fn run_command_cancellable(
    command: &mut Command,
    cancel: Option<&AtomicBool>,
) -> Result<std::process::Output> {
    use std::io::Read;
    use std::process::Stdio;
    if is_cancelled(cancel) {
        return Err(anyhow!("operation cancelled"));
    }
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let stdout_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut pipe) = stdout_pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });
    let stderr_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut pipe) = stderr_pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if is_cancelled(cancel) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = stdout_reader.join();
            let _ = stderr_reader.join();
            return Err(anyhow!("operation cancelled"));
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    };
    let stdout = stdout_reader.join().unwrap_or_default();
    let stderr = stderr_reader.join().unwrap_or_default();
    Ok(std::process::Output {
        status,
        stdout,
        stderr,
    })
}

fn download_asset(
    url: &str,
    destination: &Path,
    on_event: Option<&DownloadCallback>,
    cancel: Option<&AtomicBool>,
) -> Result<()> {
    if is_cancelled(cancel) {
        return Err(anyhow!("update download cancelled"));
    }
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    let part = unique_part_path(destination);
    if let Some(path) = local_file_url_path(url)? {
        let copied = copy_with_progress(&path, &part, on_event, cancel).with_context(|| {
            format!(
                "failed to copy update from {} to {}",
                path.display(),
                destination.display()
            )
        });
        if let Err(error) = copied {
            let _ = fs::remove_file(&part);
            return Err(error);
        }
        if is_cancelled(cancel) {
            let _ = fs::remove_file(&part);
            return Err(anyhow!("update download cancelled"));
        }
        return replace_file_atomically(&part, destination);
    }
    let emit = |event| {
        if let Some(on_event) = on_event {
            on_event(event);
        }
    };
    emit(DownloadEvent::Started {
        content_length: None,
    });
    let mut cmd = curl_command(url, UPDATE_DOWNLOAD_TIMEOUT_SECS)?;
    cmd.arg("-o").arg(&part).arg("--").arg(url);
    let output = match run_command_cancellable(&mut cmd, cancel) {
        Ok(output) => output,
        Err(error) => {
            let _ = fs::remove_file(&part);
            return Err(error).with_context(|| format!("failed to run curl for {url}"));
        }
    };
    if !output.status.success() {
        let _ = fs::remove_file(&part);
        return Err(anyhow!(
            "{}",
            command_error("update download failed", &output)
        ));
    }
    if is_cancelled(cancel) {
        let _ = fs::remove_file(&part);
        return Err(anyhow!("update download cancelled"));
    }
    let total = fs::metadata(&part).map_or(0, |meta| meta.len());
    replace_file_atomically(&part, destination)?;
    emit(DownloadEvent::Finished { total });
    Ok(())
}

/// Copy a local release file in chunks so the shells can show progress.
fn copy_with_progress(
    source: &Path,
    destination: &Path,
    on_event: Option<&DownloadCallback>,
    cancel: Option<&AtomicBool>,
) -> Result<()> {
    use std::io::{BufRead, BufReader, Write};
    let emit = |event| {
        if let Some(on_event) = on_event {
            on_event(event);
        }
    };
    if is_cancelled(cancel) {
        return Err(anyhow!("update download cancelled"));
    }
    let input = fs::File::open(source)?;
    if is_cancelled(cancel) {
        return Err(anyhow!("update download cancelled"));
    }
    let length = input.metadata()?.len();
    emit(DownloadEvent::Started {
        content_length: (length > 0).then_some(length),
    });
    let mut output = fs::File::create(destination)?;
    let mut reader = BufReader::with_capacity(256 * 1024, input);
    let mut copied = 0u64;
    loop {
        if is_cancelled(cancel) {
            return Err(anyhow!("update download cancelled"));
        }
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() {
            break;
        }
        if is_cancelled(cancel) {
            return Err(anyhow!("update download cancelled"));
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
    if is_cancelled(cancel) {
        return Err(anyhow!("update download cancelled"));
    }
    output.flush()?;
    emit(DownloadEvent::Finished { total: copied });
    Ok(())
}

fn read_url(url: &str, max_time: &str, cancel: Option<&AtomicBool>) -> Result<Vec<u8>> {
    if is_cancelled(cancel) {
        return Err(anyhow!("update check cancelled"));
    }
    if let Some(path) = local_file_url_path(url)? {
        return fs::read(&path).with_context(|| format!("failed to read {}", path.display()));
    }
    let mut cmd = curl_command(url, max_time)?;
    cmd.arg("--").arg(url);
    let output = run_command_cancellable(&mut cmd, cancel)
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

fn selected_download_path(download_dir: Option<&Path>, asset_name: &str) -> Result<PathBuf> {
    let file_name = safe_file_name(asset_name);
    let parent = match download_dir {
        Some(dir) => dir.to_path_buf(),
        None => match std::env::current_exe()
            .ok()
            .and_then(|path| path.parent().map(Path::to_path_buf))
        {
            Some(dir) => dir,
            None => create_temp_dir("iris-update")?,
        },
    };
    fs::create_dir_all(&parent)
        .with_context(|| format!("failed to create {}", parent.display()))?;
    Ok(parent.join(file_name))
}

fn unique_part_path(destination: &Path) -> PathBuf {
    let parent = destination.parent().unwrap_or_else(|| Path::new("."));
    let name = destination
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("iris-update");
    let nonce = DOWNLOAD_ATTEMPT_NONCE.fetch_add(1, Ordering::Relaxed);
    parent.join(format!(".{name}.part-{}-{nonce}", std::process::id()))
}

pub(super) fn replace_file_atomically(part: &Path, destination: &Path) -> Result<()> {
    #[cfg(windows)]
    if destination.exists() {
        let _ = fs::remove_file(destination);
    }
    if let Err(error) = fs::rename(part, destination) {
        let _ = fs::remove_file(part);
        return Err(error).with_context(|| {
            format!(
                "failed to finalize downloaded update {} -> {}",
                part.display(),
                destination.display()
            )
        });
    }
    Ok(())
}

fn write_downloaded_asset(destination: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    let part = unique_part_path(destination);
    if let Err(error) = fs::write(&part, bytes) {
        let _ = fs::remove_file(&part);
        return Err(error).with_context(|| {
            format!(
                "failed to write verified update to {}",
                destination.display()
            )
        });
    }
    replace_file_atomically(&part, destination)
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

    #[test]
    fn download_uses_atomic_unique_part_and_cancellation_kills_child() {
        let dir = tempfile::tempdir().unwrap();
        let dest = selected_download_path(Some(dir.path()), "iris-chat.tar.gz").unwrap();
        assert_eq!(dest, dir.path().join("iris-chat.tar.gz"));

        let source = dir.path().join("source.bin");
        fs::write(&source, b"verified-payload").unwrap();
        let cancel = AtomicBool::new(true);
        let source_url = url::Url::from_file_path(&source).unwrap().to_string();
        assert!(download_asset(&source_url, &dest, None, Some(&cancel)).is_err());
        assert!(!dest.exists());
        assert!(
            fs::read_dir(dir.path())
                .unwrap()
                .flatten()
                .all(|e| !e.file_name().to_string_lossy().contains(".part-")),
            "cancelled download must not leave .part files behind"
        );

        #[cfg(unix)]
        {
            let cancel_flag = Arc::new(AtomicBool::new(false));
            let trigger = Arc::clone(&cancel_flag);
            let killer = std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(60));
                trigger.store(true, Ordering::Release);
            });
            let started = std::time::Instant::now();
            let mut cmd = Command::new("sleep");
            cmd.arg("30");
            let err = run_command_cancellable(&mut cmd, Some(&cancel_flag))
                .expect_err("cancelled subprocess must fail promptly");
            killer.join().unwrap();
            assert!(err.to_string().contains("cancelled"));
            assert!(started.elapsed() < std::time::Duration::from_secs(5));
        }
    }
}

#[cfg(test)]
#[path = "desktop_update/view_tests.rs"]
mod view_tests;

#[cfg(test)]
#[path = "desktop_update_startup_tests.rs"]
mod startup_tests;
