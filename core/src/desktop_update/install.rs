//! Platform steps after the download: check the file, put the new app in
//! place while this one still runs, and hand over to a relaunch that waits
//! for this process to exit.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use anyhow::{anyhow, Context, Result};
use hashtree_updater::{HapsInstallInfo, HapsManagedUpdateResult};
use serde::Deserialize;

static BUNDLE_SWAP_NONCE: AtomicU64 = AtomicU64::new(1);

/// A downloaded update that passed its checks and is ready to install.
#[derive(Debug)]
pub(super) enum Prepared {
    /// macOS: the unpacked app bundle, inside a folder we own.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    AppBundle { bundle: PathBuf, unpacked: PathBuf },
    /// Windows: the setup program the shell starts before quitting.
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    Installer(PathBuf),
    /// Linux: a verified package the user installs themselves.
    #[cfg_attr(any(target_os = "macos", target_os = "windows"), allow(dead_code))]
    Package(PathBuf),
}

impl Prepared {
    pub(super) fn set_file_path(&mut self, path: PathBuf) {
        match self {
            Self::AppBundle { .. } => {}
            Self::Installer(existing) | Self::Package(existing) => *existing = path,
        }
    }
}

impl Drop for Prepared {
    fn drop(&mut self) {
        if let Self::AppBundle { unpacked, .. } = self {
            let _ = fs::remove_dir_all(unpacked);
        }
    }
}

#[derive(Debug)]
pub(super) enum Applied {
    /// The new app is in place; a helper reopens it once this process exits.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    Relaunch,
    /// The shell starts this installer and quits.
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    Installer(PathBuf),
    /// Linux: the verified package is ready for the user to install.
    #[cfg_attr(any(target_os = "macos", target_os = "windows"), allow(dead_code))]
    Downloaded(PathBuf),
}

#[derive(Debug)]
pub(super) enum InstallError {
    /// The folder holding the app cannot be changed by this user.
    NoPermission(String),
    Failed(anyhow::Error),
}

impl From<anyhow::Error> for InstallError {
    fn from(error: anyhow::Error) -> Self {
        Self::Failed(error)
    }
}

/// Where and how the macOS relaunch helper runs. Tests replace the program.
#[derive(Clone, Debug)]
pub(crate) struct Relaunch {
    /// Process the helper waits for before reopening the app.
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) wait_pid: u32,
    /// Program run with the app path once the process is gone.
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) program: PathBuf,
}

impl Default for Relaunch {
    fn default() -> Self {
        Self {
            wait_pid: std::process::id(),
            program: PathBuf::from("/usr/bin/open"),
        }
    }
}

/// Check the downloaded file and unpack it where needed.
pub(super) fn prepare(download: &Path, expected_len: Option<u64>) -> Result<Prepared> {
    let length = fs::metadata(download)
        .with_context(|| format!("downloaded update missing at {}", download.display()))?
        .len();
    if length == 0 {
        return Err(anyhow!("downloaded update is empty"));
    }
    if let Some(expected) = expected_len.filter(|expected| *expected > 0) {
        if expected != length {
            return Err(anyhow!(
                "downloaded update has {length} bytes, expected {expected}"
            ));
        }
    }
    prepare_platform(download)
}

#[cfg(target_os = "macos")]
fn prepare_platform(download: &Path) -> Result<Prepared> {
    let name = download
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    if !name.ends_with(".app.tar.gz") {
        return Err(anyhow!("{name} is not a Mac app archive"));
    }
    let unpacked = super::create_temp_dir("IrisChatUpdate")?;
    let unpack = run_tool(
        std::process::Command::new("/usr/bin/tar")
            .arg("-xzf")
            .arg(download)
            .arg("-C")
            .arg(&unpacked),
        "unpack the update",
    )
    .and_then(|()| {
        find_app_bundle(&unpacked).ok_or_else(|| anyhow!("the update has no Iris Chat app"))
    });
    match unpack {
        Ok(bundle) => Ok(Prepared::AppBundle { bundle, unpacked }),
        Err(error) => {
            let _ = fs::remove_dir_all(&unpacked);
            Err(error)
        }
    }
}

#[cfg(target_os = "windows")]
fn prepare_platform(download: &Path) -> Result<Prepared> {
    verify_windows_installer(download)?;
    Ok(Prepared::Installer(download.to_path_buf()))
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn prepare_platform(download: &Path) -> Result<Prepared> {
    verify_linux_package(download)?;
    Ok(Prepared::Package(download.to_path_buf()))
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(super) fn verify_windows_installer(download: &Path) -> Result<()> {
    if file_extension_lower(download) != "exe" {
        return Err(anyhow!("{} is not a Windows installer", download.display()));
    }
    if read_magic(download, 2)? != b"MZ" {
        return Err(anyhow!(
            "{} is not a valid Windows installer",
            download.display()
        ));
    }
    Ok(())
}

#[cfg_attr(any(target_os = "macos", target_os = "windows"), allow(dead_code))]
pub(super) fn verify_linux_package(download: &Path) -> Result<()> {
    let ext = file_extension_lower(download);
    let expected: &[u8] = match ext.as_str() {
        "deb" => b"!<arch>\n",
        "gz" | "tgz" => &[0x1f, 0x8b],
        "rpm" => &[0xed, 0xab, 0xee, 0xdb],
        "zst" => &[0x28, 0xb5, 0x2f, 0xfd],
        "appimage" => b"\x7fELF",
        _ => {
            return Err(anyhow!(
                "{} is not a supported Linux package",
                download.display()
            ));
        }
    };
    if read_magic(download, expected.len())?.as_slice() == expected {
        Ok(())
    } else {
        Err(anyhow!(
            "{} is not a valid Linux package",
            download.display()
        ))
    }
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
fn read_magic(path: &Path, len: usize) -> Result<Vec<u8>> {
    use std::io::Read;
    let mut file =
        fs::File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
    let mut magic = vec![0u8; len];
    file.read_exact(&mut magic)
        .with_context(|| format!("downloaded update at {} is truncated", path.display()))?;
    Ok(magic)
}

fn file_extension_lower(path: &Path) -> String {
    path.extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

/// macOS: the running app's Apple-anchored signer and bundle ID must match the update.
#[cfg(target_os = "macos")]
pub(super) fn check_signature(running_app: Option<&Path>, prepared: &Prepared) -> Result<()> {
    let (Some(running_app), Prepared::AppBundle { bundle, .. }) = (running_app, prepared) else {
        return Ok(());
    };
    check_existing_bundle_signature(Some(running_app), bundle)
}

#[cfg(target_os = "macos")]
pub(super) fn check_existing_bundle_signature(
    running_app: Option<&Path>,
    bundle: &Path,
) -> Result<()> {
    let Some(running_app) = running_app else {
        return Ok(());
    };
    // Development builds are not signed by a team; nothing to compare.
    let Some((team, identifier)) = signing_identity(running_app) else {
        return Ok(());
    };
    verify_bundle_signature(bundle, &team, &identifier)
}

/// Inline `-R` requirement for `/usr/bin/codesign`: the leading `=` tells
/// `codesign` to compile literal requirement source text instead of reading
/// a file path.
#[cfg(target_os = "macos")]
fn codesign_requirement(team: &str, identifier: &str) -> String {
    format!(
        "=anchor apple generic and identifier \"{identifier}\" and certificate leaf[subject.OU] = \"{team}\""
    )
}

#[cfg(target_os = "macos")]
fn verify_bundle_signature(bundle: &Path, team: &str, identifier: &str) -> Result<()> {
    let requirement = codesign_requirement(team, identifier);
    run_tool(
        std::process::Command::new("/usr/bin/codesign")
            .args(["--verify", "--deep", "--strict", "-R"])
            .arg(&requirement)
            .arg(bundle),
        "verify the update's signature",
    )?;
    match signing_identity(bundle) {
        Some((update_team, update_id)) if update_team == team && update_id == identifier => Ok(()),
        Some((update_team, update_id)) => Err(anyhow!(
            "update is signed by {update_team} ({update_id}), expected {team} ({identifier})"
        )),
        None => Err(anyhow!("update is not validly signed by {team}")),
    }
}

#[cfg(not(target_os = "macos"))]
pub(super) fn check_signature(_running_app: Option<&Path>, _prepared: &Prepared) -> Result<()> {
    Ok(())
}

#[cfg(target_os = "macos")]
fn signing_identity(bundle: &Path) -> Option<(String, String)> {
    let output = std::process::Command::new("/usr/bin/codesign")
        .args(["-dv", "--verbose=2"])
        .arg(bundle)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let team = stderr
        .lines()
        .find_map(|line| line.strip_prefix("TeamIdentifier="))
        .map(str::trim)
        .filter(|team| {
            !team.is_empty()
                && *team != "not set"
                && team.bytes().all(|b| b.is_ascii_alphanumeric())
        })
        .map(str::to_owned)?;
    let identifier = stderr
        .lines()
        .find_map(|line| line.strip_prefix("Identifier="))
        .map(str::trim)
        .filter(|id| {
            !id.is_empty()
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
        })
        .map(str::to_owned)?;
    Some((team, identifier))
}

/// Install the prepared update. On macOS the new bundle replaces the old one
/// now, so a failure is reported while the app is still open. On Linux, never
/// execute or auto-open the package: stop at a verified download.
pub(super) fn apply(
    prepared: Prepared,
    app_path: Option<&Path>,
    relaunch: &Relaunch,
) -> Result<Applied, InstallError> {
    match &prepared {
        Prepared::Installer(path) => Ok(Applied::Installer(path.clone())),
        Prepared::Package(path) => {
            prepare_linux_package_for_user(path)?;
            Ok(Applied::Downloaded(path.clone()))
        }
        Prepared::AppBundle { bundle, .. } => app_path
            .ok_or_else(|| InstallError::Failed(anyhow!("the app's location is unknown")))
            .and_then(|app| replace_bundle(bundle, app, relaunch))
            .map(|()| Applied::Relaunch),
    }
}

#[cfg(unix)]
fn prepare_linux_package_for_user(path: &Path) -> Result<(), InstallError> {
    if file_extension_lower(path) == "appimage" {
        use std::os::unix::fs::PermissionsExt;
        let metadata = fs::symlink_metadata(path)
            .with_context(|| format!("failed to inspect {}", path.display()))?;
        if !metadata.is_file() {
            return Err(anyhow!("{} is not a regular file", path.display()).into());
        }
        let mut permissions = metadata.permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(path, permissions)
            .with_context(|| format!("failed to make {} executable", path.display()))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn prepare_linux_package_for_user(_path: &Path) -> Result<(), InstallError> {
    Ok(())
}

fn bundle_swap_paths(parent: &Path, name: &str) -> (PathBuf, PathBuf) {
    let pid = std::process::id();
    let nonce = BUNDLE_SWAP_NONCE.fetch_add(1, Ordering::Relaxed);
    let staged = parent.join(format!(".{name}.update-{pid}-{nonce}"));
    let previous = parent.join(format!(".{name}.previous-{pid}-{nonce}"));
    (staged, previous)
}

fn replace_bundle(bundle: &Path, app: &Path, relaunch: &Relaunch) -> Result<(), InstallError> {
    let parent = app
        .parent()
        .ok_or_else(|| InstallError::Failed(anyhow!("{} has no folder", app.display())))?;
    let name = app
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| InstallError::Failed(anyhow!("{} has no name", app.display())))?;
    let (staged, previous) = bundle_swap_paths(parent, name);
    let no_permission = || InstallError::NoPermission(folder_name(parent));
    let _ = fs::remove_dir_all(&staged);
    let _ = fs::remove_dir_all(&previous);
    // Copy inside the app's own folder so both swaps below are renames.
    fs::create_dir(&staged).map_err(|error| match error.kind() {
        std::io::ErrorKind::PermissionDenied => no_permission(),
        _ => InstallError::Failed(anyhow!(error).context("prepare the app folder")),
    })?;
    let _ = fs::remove_dir(&staged);
    if let Err(error) = copy_bundle(bundle, &staged) {
        let _ = fs::remove_dir_all(&staged);
        return Err(error.into());
    }
    if let Err(error) = fs::rename(app, &previous) {
        let _ = fs::remove_dir_all(&staged);
        return Err(match error.kind() {
            std::io::ErrorKind::PermissionDenied => no_permission(),
            _ => InstallError::Failed(anyhow!(error).context("move the current app aside")),
        });
    }
    let restore = |cause: anyhow::Error| {
        let _ = fs::remove_dir_all(app);
        let _ = fs::rename(&previous, app);
        let _ = fs::remove_dir_all(&staged);
        InstallError::Failed(cause)
    };
    if let Err(error) = fs::rename(&staged, app) {
        return Err(restore(anyhow!(error).context("put the new app in place")));
    }
    spawn_relaunch(relaunch, app, &previous).map_err(restore)
}

#[cfg(unix)]
fn copy_bundle(from: &Path, to: &Path) -> Result<()> {
    let tool = if cfg!(target_os = "macos") {
        "/usr/bin/ditto"
    } else {
        "cp"
    };
    let mut command = std::process::Command::new(tool);
    if !cfg!(target_os = "macos") {
        command.arg("-R");
    }
    run_tool(command.arg(from).arg(to), "copy the new app")
}

#[cfg(not(unix))]
fn copy_bundle(_from: &Path, _to: &Path) -> Result<()> {
    Err(anyhow!("app bundles are only installed on macOS"))
}

#[cfg(unix)]
const RELAUNCH_SWAP_SCRIPT: &str = r#"pid="$1"; app="$2"; previous="$3"; program="$4"
tries=0
while [ "$pid" -gt 0 ] && kill -0 "$pid" 2>/dev/null && [ "$tries" -lt 1200 ]; do
  sleep 0.1
  tries=$((tries + 1))
done
if [ "$pid" -gt 0 ] && kill -0 "$pid" 2>/dev/null; then
  exit 1
fi
rm -rf "$previous"
exec "$program" "$app""#;

/// Wait for the running app to exit before reopening it. Reopening earlier
/// reaches the old process or loses the single-instance lock to it, and then
/// no app comes back at all.
#[cfg(unix)]
fn spawn_relaunch(relaunch: &Relaunch, app: &Path, previous: &Path) -> Result<()> {
    use std::os::unix::process::CommandExt;
    std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(RELAUNCH_SWAP_SCRIPT)
        .arg("iris-chat-relaunch")
        .arg(relaunch.wait_pid.to_string())
        .arg(app)
        .arg(previous)
        .arg(&relaunch.program)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        // Survive the app quitting and any signal sent to its group.
        .process_group(0)
        .spawn()
        .map(drop)
        .context("start the relaunch helper")
}

#[cfg(not(unix))]
fn spawn_relaunch(_relaunch: &Relaunch, _app: &Path, _previous: &Path) -> Result<()> {
    Err(anyhow!("relaunching is only supported on macOS"))
}

#[cfg(all(unix, target_os = "macos"))]
const RELAUNCH_HAPS_MACOS_SCRIPT: &str = r#"pid="$1"; app="$2"; program="$3"
tries=0
while [ "$pid" -gt 0 ] && kill -0 "$pid" 2>/dev/null && [ "$tries" -lt 1200 ]; do
  sleep 0.1
  tries=$((tries + 1))
done
if [ "$pid" -gt 0 ] && kill -0 "$pid" 2>/dev/null; then
  exit 1
fi
exec "$program" "$app""#;

#[cfg(all(unix, not(target_os = "macos")))]
const RELAUNCH_HAPS_UNIX_SCRIPT: &str = r#"pid="$1"; app="$2"
tries=0
while [ "$pid" -gt 0 ] && kill -0 "$pid" 2>/dev/null && [ "$tries" -lt 1200 ]; do
  sleep 0.1
  tries=$((tries + 1))
done
if [ "$pid" -gt 0 ] && kill -0 "$pid" 2>/dev/null; then
  exit 1
fi
exec "$app""#;

/// Wait for the running process to exit, then launch a newly installed Haps
/// slot target without deleting any directory.
#[cfg(unix)]
pub(super) fn relaunch_haps_target(relaunch: &Relaunch, target: &Path) -> Result<()> {
    use std::os::unix::process::CommandExt;
    if skip_open() {
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(RELAUNCH_HAPS_MACOS_SCRIPT)
            .arg("iris-chat-haps-relaunch")
            .arg(relaunch.wait_pid.to_string())
            .arg(target)
            .arg(&relaunch.program)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .process_group(0)
            .spawn()
            .map(drop)
            .context("start the relaunch helper")
    }
    #[cfg(not(target_os = "macos"))]
    {
        std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(RELAUNCH_HAPS_UNIX_SCRIPT)
            .arg("iris-chat-haps-relaunch")
            .arg(relaunch.wait_pid.to_string())
            .arg(target)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .process_group(0)
            .spawn()
            .map(drop)
            .context("start the relaunch helper")
    }
}

#[cfg(not(unix))]
pub(super) fn relaunch_haps_target(relaunch: &Relaunch, target: &Path) -> Result<()> {
    if skip_open() {
        return Ok(());
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const SCRIPT: &str = r"param([int]$AppPid, [string]$App)
$deadline = (Get-Date).AddSeconds(60)
while (Get-Process -Id $AppPid -ErrorAction SilentlyContinue) {
  if ((Get-Date) -gt $deadline) { exit 1 }
  Start-Sleep -Milliseconds 200
}
Start-Process -FilePath $App
";
        let nonce = BUNDLE_SWAP_NONCE.fetch_add(1, Ordering::Relaxed);
        let script = std::env::temp_dir().join(format!(
            "iris-chat-haps-relaunch-{}-{nonce}.ps1",
            std::process::id()
        ));
        fs::write(&script, SCRIPT).context("write relaunch helper")?;
        std::process::Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-WindowStyle",
                "Hidden",
                "-File",
            ])
            .arg(&script)
            .arg("-AppPid")
            .arg(std::process::id().to_string())
            .arg("-App")
            .arg(target)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP)
            .spawn()
            .map(drop)
            .context("start the relaunch helper")
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (relaunch, target);
        Err(anyhow!("relaunching is not supported on this platform"))
    }
}

pub(super) fn apply_haps_update_cancellable(
    info: &HapsInstallInfo,
    release_id: Option<&str>,
    cancel: Option<&AtomicBool>,
) -> Result<HapsManagedUpdateResult> {
    let haps_bin = hashtree_updater::find_haps_binary(&info.home);
    apply_haps_update_with_bin(&haps_bin, info, release_id, cancel)
}

fn apply_haps_update_with_bin(
    haps_bin: &Path,
    info: &HapsInstallInfo,
    release_id: Option<&str>,
    cancel: Option<&AtomicBool>,
) -> Result<HapsManagedUpdateResult> {
    let mut cmd = std::process::Command::new(haps_bin);
    cmd.arg("--home")
        .arg(&info.home)
        .arg("update")
        .arg(info.package_identity())
        .arg("--if-current")
        .arg(&info.current_release_id)
        .arg("--json");
    if let Some(release_id) = release_id
        .map(str::trim)
        .filter(|id| is_64_lower_hex(id))
    {
        cmd.arg("--release").arg(release_id);
    }
    let output = super::run_command_cancellable(&mut cmd, cancel).with_context(|| {
        format!(
            "failed to run {} for Haps-managed update",
            haps_bin.display()
        )
    })?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        let message = parse_haps_json_error(&stdout)
            .or_else(|| {
                let err = stderr.trim();
                (!err.is_empty()).then(|| err.to_string())
            })
            .or_else(|| {
                let out = stdout.trim();
                (!out.is_empty()).then(|| out.to_string())
            })
            .unwrap_or_else(|| format!("exit status {}", output.status));
        return Err(anyhow!("haps update failed: {message}"));
    }
    parse_haps_update_output(info, &stdout)
}

pub(super) fn rollback_haps_install_cancellable(
    info: &HapsInstallInfo,
    cancel: Option<&AtomicBool>,
) -> Result<()> {
    let haps_bin = hashtree_updater::find_haps_binary(&info.home);
    rollback_haps_install_with_bin(&haps_bin, info, cancel)
}

fn rollback_haps_install_with_bin(
    haps_bin: &Path,
    info: &HapsInstallInfo,
    cancel: Option<&AtomicBool>,
) -> Result<()> {
    let mut cmd = std::process::Command::new(haps_bin);
    cmd.arg("--home")
        .arg(&info.home)
        .arg("--non-interactive")
        .arg("rollback")
        .arg(info.package_identity());
    let output = super::run_command_cancellable(&mut cmd, cancel).with_context(|| {
        format!(
            "failed to run {} for Haps rollback",
            haps_bin.display()
        )
    })?;
    if !output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let message = parse_haps_json_error(&stdout)
            .or_else(|| {
                let err = stderr.trim();
                (!err.is_empty()).then(|| err.to_string())
            })
            .or_else(|| {
                let out = stdout.trim();
                (!out.is_empty()).then(|| out.to_string())
            })
            .unwrap_or_else(|| format!("exit status {}", output.status));
        return Err(anyhow!("haps rollback failed: {message}"));
    }
    Ok(())
}

pub(super) fn is_64_lower_hex(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[derive(Deserialize)]
struct HapsCliErrorEnvelope {
    error: Option<HapsCliErrorDetail>,
}

#[derive(Deserialize)]
struct HapsCliErrorDetail {
    message: Option<String>,
}

fn parse_haps_json_error(stdout: &str) -> Option<String> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return None;
    }
    let envelope: HapsCliErrorEnvelope = serde_json::from_str(trimmed).ok()?;
    envelope
        .error
        .and_then(|err| err.message)
        .map(|msg| msg.trim().to_string())
        .filter(|msg| !msg.is_empty())
}

#[derive(Deserialize)]
struct HapsCliInstallEnvelope {
    #[serde(default)]
    status: String,
    release: HapsCliReleaseJson,
    #[serde(default)]
    install_dir: Option<PathBuf>,
    #[serde(default)]
    app_path: Option<PathBuf>,
    #[serde(default)]
    command_paths: BTreeMap<String, PathBuf>,
}

#[derive(Deserialize)]
struct HapsCliReleaseJson {
    release_id: String,
    package: HapsCliPackageJson,
}

#[derive(Deserialize)]
struct HapsCliPackageJson {
    name: String,
    version: String,
    #[serde(default)]
    app: Option<String>,
    #[serde(default)]
    commands: BTreeMap<String, String>,
}

fn validate_safe_relative_path(path: &str) -> bool {
    if path.is_empty() || path.len() > 4096 || path.starts_with('/') {
        return false;
    }
    path.split('/').all(|segment| {
        !segment.is_empty()
            && segment != "."
            && segment != ".."
            && !segment.ends_with(['.', ' '])
            && !segment
                .chars()
                .any(|c| c.is_control() || "\\:<>\"|?*".contains(c))
    })
}

fn parse_haps_update_output(
    info: &HapsInstallInfo,
    stdout: &str,
) -> Result<HapsManagedUpdateResult> {
    let trimmed = stdout.trim();
    let parsed: HapsCliInstallEnvelope = serde_json::from_str(trimmed)
        .context("failed to parse `haps update --json` output")?;
    if !parsed.status.is_empty() && parsed.status != "installed" && parsed.status != "current" {
        return Err(anyhow!(
            "unexpected `haps update --json` status: {}",
            parsed.status
        ));
    }
    let package = parsed.release.package.name;
    let version = parsed.release.package.version;
    let release_id = parsed.release.release_id;
    let tag = if version.starts_with('v') || version.starts_with('V') {
        version.clone()
    } else {
        format!("v{version}")
    };
    let install_dir = parsed.install_dir.unwrap_or_else(|| {
        info.home
            .join("packages")
            .join(&info.publisher_hex)
            .join(&package)
            .join(&release_id)
    });
    let app_path = parsed.app_path.or_else(|| {
        parsed
            .release
            .package
            .app
            .as_deref()
            .filter(|rel| validate_safe_relative_path(rel))
            .map(|rel| install_dir.join(rel))
    });
    let mut command_paths = parsed.command_paths;
    if command_paths.is_empty() {
        for (cmd_name, rel) in &parsed.release.package.commands {
            if validate_safe_relative_path(rel) {
                command_paths.insert(cmd_name.clone(), install_dir.join(rel));
            }
        }
    }
    let updated = release_id != info.current_release_id;
    Ok(HapsManagedUpdateResult {
        package,
        version,
        tag,
        release_id,
        updated,
        install_dir,
        app_path,
        command_paths,
    })
}

#[cfg(unix)]
fn run_tool(command: &mut std::process::Command, what: &str) -> Result<()> {
    let output = command
        .stdin(std::process::Stdio::null())
        .output()
        .with_context(|| format!("couldn't {what}"))?;
    if output.status.success() {
        return Ok(());
    }
    Err(anyhow!(
        "{}",
        super::command_error(&format!("couldn't {what}"), &output)
    ))
}

fn skip_open() -> bool {
    std::env::var("IRIS_UPDATE_SKIP_OPEN")
        .ok()
        .is_some_and(|value| {
            let trimmed = value.trim();
            trimmed == "1" || trimmed.eq_ignore_ascii_case("true")
        })
}

pub(super) fn open_url(url: &str) -> Result<()> {
    if skip_open() {
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    {
        run_tool(
            std::process::Command::new("/usr/bin/open").arg(url),
            "open the download page",
        )
    }
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("explorer.exe")
            .arg(url)
            .spawn()
            .map(drop)
            .context("couldn't open the download page")
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        run_tool(
            std::process::Command::new("xdg-open").arg(url),
            "open the download page",
        )
    }
}

pub(super) fn reveal(path: &Path) -> Result<()> {
    if !path.exists() {
        return Err(anyhow!("downloaded update missing at {}", path.display()));
    }
    if skip_open() {
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    {
        run_tool(
            std::process::Command::new("/usr/bin/open")
                .arg("-R")
                .arg(path),
            "show the download in Finder",
        )
    }
    #[cfg(target_os = "windows")]
    {
        let mut select = std::ffi::OsString::from("/select,");
        select.push(path.as_os_str());
        std::process::Command::new("explorer.exe")
            .arg(select)
            .spawn()
            .map(drop)
            .context("couldn't show the download")
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let folder = path.parent().unwrap_or(path);
        run_tool(
            std::process::Command::new("xdg-open").arg(folder),
            "open the download folder",
        )
    }
}

pub(super) fn open_installer(path: &Path) -> Result<()> {
    if !path.exists() {
        return Err(anyhow!("installer missing at {}", path.display()));
    }
    if skip_open() {
        return Ok(());
    }
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("explorer.exe")
            .arg(path)
            .spawn()
            .map(drop)
            .context("couldn't open the installer")
    }
    #[cfg(not(target_os = "windows"))]
    {
        // macOS and Linux never auto-execute a downloaded file via fallback.
        reveal(path)
    }
}

#[cfg(target_os = "macos")]
fn find_app_bundle(directory: &Path) -> Option<PathBuf> {
    let mut pending = vec![(directory.to_path_buf(), 0usize)];
    while let Some((folder, depth)) = pending.pop() {
        for entry in fs::read_dir(&folder).ok()?.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name == "Iris Chat.app" || name == "IrisChatMac.app" {
                return Some(path);
            }
            if depth < 2 && path.is_dir() && !name.ends_with(".app") {
                pending.push((path, depth + 1));
            }
        }
    }
    None
}

fn folder_name(folder: &Path) -> String {
    folder
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| folder.display().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepared_app_bundle_cleans_up_unpacked_dir_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let unpacked = dir.path().join("unpacked");
        let bundle = unpacked.join("Iris Chat.app");
        fs::create_dir_all(&bundle).unwrap();
        {
            let _prepared = Prepared::AppBundle {
                bundle: bundle.clone(),
                unpacked: unpacked.clone(),
            };
            assert!(unpacked.exists());
        }
        assert!(!unpacked.exists());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn codesign_requirement_uses_inline_prefix() {
        assert_eq!(
            codesign_requirement("TEAM123456", "com.example.irischat"),
            "=anchor apple generic and identifier \"com.example.irischat\" and certificate leaf[subject.OU] = \"TEAM123456\""
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn verify_bundle_signature_compiles_inline_requirement_against_real_codesign() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let bundle = dir.path().join("Iris Chat.app");
        let exec = bundle.join("Contents/MacOS/Iris Chat");
        fs::create_dir_all(exec.parent().unwrap()).unwrap();
        fs::write(&exec, b"#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&exec, fs::Permissions::from_mode(0o755)).unwrap();

        let signed = std::process::Command::new("/usr/bin/codesign")
            .args([
                "--force",
                "--sign",
                "-",
                "--identifier",
                "com.example.irischat",
            ])
            .arg(&bundle)
            .output()
            .unwrap();
        assert!(
            signed.status.success(),
            "ad-hoc codesign failed: {}",
            String::from_utf8_lossy(&signed.stderr)
        );

        let err = verify_bundle_signature(&bundle, "TEAM123456", "com.example.irischat")
            .expect_err("ad-hoc bundle must not satisfy Apple-anchored team requirement");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("failed to satisfy"),
            "expected compiled requirement mismatch, got: {msg}"
        );
        assert!(
            !msg.contains("invalid requirement specification")
                && !msg.contains("No such file or directory"),
            "codesign treated inline requirement as a file path: {msg}"
        );
    }

    #[test]
    fn bundle_swap_paths_are_unique_and_unix_relaunch_and_haps_rollback_guards_hold() {
        let dir = tempfile::tempdir().unwrap();
        let (staged_a, prev_a) = bundle_swap_paths(dir.path(), "Iris Chat.app");
        let (staged_b, prev_b) = bundle_swap_paths(dir.path(), "Iris Chat.app");
        assert_ne!(staged_a, staged_b);
        assert_ne!(prev_a, prev_b);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            // 1. Production Unix relaunch scripts MUST abort instead of deleting `$previous`
            // or relaunching while the old process is still alive.
            assert!(RELAUNCH_SWAP_SCRIPT
                .contains("if [ \"$pid\" -gt 0 ] && kill -0 \"$pid\" 2>/dev/null; then"));
            let fast_script = RELAUNCH_SWAP_SCRIPT.replace("1200", "2");
            let prev_dir = dir.path().join("previous-backup");
            fs::create_dir_all(&prev_dir).unwrap();
            let marker = dir.path().join("relaunched.marker");
            let relauncher = dir.path().join("relaunch.sh");
            fs::write(
                &relauncher,
                format!("#!/bin/sh\ntouch '{}'\n", marker.display()),
            )
            .unwrap();
            fs::set_permissions(&relauncher, fs::Permissions::from_mode(0o755)).unwrap();

            let mut live = std::process::Command::new("sleep")
                .arg("30")
                .spawn()
                .unwrap();
            let status = std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(&fast_script)
                .arg("iris-chat-relaunch-test")
                .arg(live.id().to_string())
                .arg(dir.path().join("Iris Chat.app"))
                .arg(&prev_dir)
                .arg(&relauncher)
                .status()
                .unwrap();
            let _ = live.kill();
            let _ = live.wait();
            assert!(!status.success(), "timed-out relaunch script must exit non-zero");
            assert!(
                prev_dir.exists(),
                "timed-out relaunch script must NOT delete backup while old PID is alive"
            );
            assert!(
                !marker.exists(),
                "timed-out relaunch script must NOT relaunch while old PID is alive"
            );

            // 2. Mock haps verifies --release pinning and rollback invocation.
            let log_file = dir.path().join("haps.log");
            let fake_haps = dir.path().join("fake-haps.sh");
            let old_rel = "11".repeat(32);
            let new_rel = "22".repeat(32);
            let pub_hex = "aa".repeat(32);
            fs::write(
                &fake_haps,
                format!(
                    "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nif [ \"$3\" = \"update\" ]; then\n  printf '{{\"status\":\"installed\",\"release\":{{\"release_id\":\"{new_rel}\",\"package\":{{\"name\":\"iris-chat\",\"version\":\"2099.1.1\",\"commands\":{{\"iris-chat\":\"bin/iris-chat\"}}}}}}}}'\nfi\n",
                    log_file.display()
                ),
            )
            .unwrap();
            fs::set_permissions(&fake_haps, fs::Permissions::from_mode(0o755)).unwrap();
            let info = HapsInstallInfo {
                home: dir.path().join("haps-home"),
                publisher_hex: pub_hex.clone(),
                package: "iris-chat".to_string(),
                current_release_id: old_rel.clone(),
            };
            let applied =
                apply_haps_update_with_bin(&fake_haps, &info, Some(&new_rel), None).unwrap();
            assert!(applied.updated);
            assert_eq!(applied.release_id, new_rel);
            rollback_haps_install_with_bin(&fake_haps, &info, None).unwrap();

            let log = fs::read_to_string(&log_file).unwrap();
            let lines: Vec<&str> = log.lines().collect();
            assert_eq!(lines.len(), 2);
            assert!(lines[0].contains(&format!("--release {new_rel}")));
            assert!(lines[0].contains(&format!("--if-current {old_rel}")));
            assert!(lines[1].contains(&format!("--non-interactive rollback {pub_hex}/iris-chat")));
        }
    }
}
