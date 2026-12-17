//! The desktop update flow: check, then on Install fetch, download, verify,
//! install and restart. Every step and failure is sent to the shell as a
//! finished view, and every network step has a time limit.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use hashtree_updater::{DownloadCallback, DownloadEvent, HapsInstallInfo};
use serde::{Deserialize, Serialize};

use super::install::{self, Applied, InstallError, Relaunch};
use super::store::{CheckOutcome, PendingUpdate, SavedDownload, SavedStatus, UpdateStore};
use super::view::{
    desktop_update_view_for_platform, fallback_action, DesktopPlatform, DesktopUpdateFailure,
    DesktopUpdateSnapshot, DesktopUpdateStage, DesktopUpdateView, FallbackAction, RELEASES_URL,
};
use super::{
    run_app_update, unix_timestamp, version_is_newer, IrisDesktopUpdateResult, UpdateOperation,
    UpdateRun, UpdateSource, SECURE_SOURCE_NAME,
};

const CHECK_TIMEOUT: Duration = Duration::from_secs(60);
/// From pressing Install until the first byte of the download.
const FETCH_TIMEOUT: Duration = Duration::from_secs(60);
/// Longest wait for more data once the download has started.
const STALL_TIMEOUT: Duration = Duration::from_secs(45);
/// Unpacking and checking a downloaded app is local work.
const PREPARE_TIMEOUT: Duration = Duration::from_secs(120);
/// Wait for the app to exit once the update has handed off to the relauncher/installer.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(65);
/// How long to show the post-restart "Updated to vX" banner before clearing it.
const UPDATED_NOTICE_DURATION: Duration = Duration::from_secs(20);
const PROGRESS_INTERVAL: Duration = Duration::from_millis(150);
const HAPS_ROLLBACK_TIMEOUT: Duration = Duration::from_secs(30);
const HAPS_RELEASE_FILE: &str = "update-haps-release.json";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct SavedHapsRelease {
    version: String,
    release_id: String,
}

fn load_saved_haps_release(state_dir: &Path, expected_version: &str) -> Option<String> {
    let bytes = std::fs::read(state_dir.join(HAPS_RELEASE_FILE)).ok()?;
    let saved: SavedHapsRelease = serde_json::from_slice(&bytes).ok()?;
    (saved.version == expected_version && install::is_64_lower_hex(&saved.release_id))
        .then_some(saved.release_id)
}

fn save_haps_release(state_dir: &Path, version: &str, release_id: &str) {
    if !install::is_64_lower_hex(release_id) {
        return;
    }
    let Ok(bytes) = serde_json::to_vec(&SavedHapsRelease {
        version: version.to_string(),
        release_id: release_id.to_string(),
    }) else {
        return;
    };
    if std::fs::create_dir_all(state_dir).is_err() {
        return;
    }
    let destination = state_dir.join(HAPS_RELEASE_FILE);
    let part = super::unique_part_path(&destination);
    if std::fs::write(&part, bytes).is_ok() {
        let _ = super::replace_file_atomically(&part, &destination);
    } else {
        let _ = std::fs::remove_file(&part);
    }
}

fn clear_saved_haps_release(state_dir: &Path) {
    let _ = std::fs::remove_file(state_dir.join(HAPS_RELEASE_FILE));
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum InstallRoute {
    Haps(HapsInstallInfo),
    HapsManagedBlocked,
    Direct,
}

fn select_install_route(
    manifest_override: Option<&str>,
    haps_install: Option<HapsInstallInfo>,
    is_haps_managed: bool,
) -> InstallRoute {
    if manifest_override
        .filter(|value| !value.trim().is_empty())
        .is_some()
    {
        return InstallRoute::Direct;
    }
    if let Some(info) = haps_install {
        return InstallRoute::Haps(info);
    }
    if is_haps_managed {
        return InstallRoute::HapsManagedBlocked;
    }
    InstallRoute::Direct
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum OpenRequest {
    Url(String),
    Reveal(PathBuf),
    Installer(PathBuf),
}

pub(crate) type OpenHandler = Arc<dyn Fn(OpenRequest) -> anyhow::Result<()> + Send + Sync>;

#[uniffi::export(callback_interface)]
pub trait DesktopUpdateObserver: Send + Sync + 'static {
    /// Called from a background thread; hop to the UI thread to render.
    fn desktop_update_changed(&self, view: DesktopUpdateView);
}

#[derive(Clone)]
pub(crate) struct UpdaterConfig {
    pub(crate) current_version: String,
    pub(crate) state_dir: PathBuf,
    pub(crate) app_path: Option<PathBuf>,
    pub(crate) download_dir: PathBuf,
    pub(crate) manifest_url: Option<String>,
    pub(crate) check_timeout: Duration,
    pub(crate) fetch_timeout: Duration,
    pub(crate) stall_timeout: Duration,
    pub(crate) close_timeout: Duration,
    pub(crate) notice_duration: Duration,
    pub(crate) relaunch: Relaunch,
    pub(crate) open_handler: Option<OpenHandler>,
    pub(crate) platform: DesktopPlatform,
}

impl UpdaterConfig {
    fn production(state_dir: PathBuf, app_path: Option<PathBuf>) -> Self {
        let download_dir = std::env::var("IRIS_UPDATE_DOWNLOAD_DIR")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| state_dir.join("downloads"));
        Self {
            current_version: super::current_version().to_string(),
            state_dir,
            app_path,
            download_dir,
            manifest_url: None,
            check_timeout: CHECK_TIMEOUT,
            fetch_timeout: FETCH_TIMEOUT,
            stall_timeout: STALL_TIMEOUT,
            close_timeout: CLOSE_TIMEOUT,
            notice_duration: UPDATED_NOTICE_DURATION,
            relaunch: Relaunch::default(),
            open_handler: None,
            platform: DesktopPlatform::current(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Activity {
    Idle,
    AutoCheck { install_when_found: bool },
    ManualCheck { install_when_found: bool },
    Installing,
}

impl Activity {
    fn is_foreground_busy(self) -> bool {
        matches!(self, Self::ManualCheck { .. } | Self::Installing)
    }
}

struct State {
    stage: DesktopUpdateStage,
    /// The newest verified update that this app can install.
    available: Option<String>,
    /// Verified Haps `kind 30078` release ID pinned for `available`.
    haps_release_id: Option<String>,
    /// The verified download file on disk, if one exists.
    download_path: Option<PathBuf>,
    last_checked_secs: Option<u64>,
    diagnostic: Option<String>,
    activity: Activity,
    attempt: u64,
}

pub(crate) struct Updater {
    config: UpdaterConfig,
    store: UpdateStore,
    state: Mutex<State>,
    observer: Arc<dyn DesktopUpdateObserver>,
}

/// One updater per desktop app. The shell renders each view it receives and
/// calls `perform_action` for the view's button.
#[derive(uniffi::Object)]
pub struct FfiDesktopUpdater {
    inner: Arc<Updater>,
}

#[uniffi::export]
impl FfiDesktopUpdater {
    /// `state_dir` keeps the last check and the update started before a
    /// restart; `app_path` is the running app bundle on macOS.
    #[uniffi::constructor]
    pub fn new(
        observer: Box<dyn DesktopUpdateObserver>,
        state_dir: String,
        app_path: Option<String>,
    ) -> Arc<Self> {
        let app_path = app_path
            .filter(|path| !path.trim().is_empty())
            .map(PathBuf::from);
        let config = UpdaterConfig::production(PathBuf::from(state_dir), app_path);
        Arc::new(Self {
            inner: Updater::new(config, observer.into()),
        })
    }

    pub fn view(&self) -> DesktopUpdateView {
        self.inner.view()
    }

    /// Look for a newer release. Automatic checks keep the current message
    /// until they finish. `install_when_found` starts Install right away.
    pub fn check(&self, manual: bool, install_when_found: bool) {
        self.inner.check(manual, install_when_found);
    }

    pub fn install(&self) {
        self.inner.install();
    }

    /// What the primary button does: Install, Download update, Show download, or Retry.
    pub fn perform_action(&self) {
        self.inner.perform_action();
    }

    /// What the fallback button does on failure: Download page, Show in Finder, or Open installer.
    pub fn perform_secondary_action(&self) {
        self.inner.perform_secondary_action();
    }

    /// Windows: the shell could not start the installer it was given.
    pub fn installer_failed(&self, reason: String) {
        self.inner.installer_failed(reason);
    }
}

enum Waited<T> {
    Done(T),
    TimedOut,
}

/// Run blocking network/subprocess work on its own thread with a cancellation
/// flag so a timed-out step kills its child process instead of racing retries.
fn run_with_limit<T, F>(name: &str, limit: Duration, work: F) -> Waited<anyhow::Result<T>>
where
    T: Send + 'static,
    F: FnOnce(Arc<AtomicBool>) -> anyhow::Result<T> + Send + 'static,
{
    let cancel = Arc::new(AtomicBool::new(false));
    let worker_cancel = Arc::clone(&cancel);
    let (sender, receiver) = mpsc::channel();
    let spawned = thread::Builder::new().name(name.into()).spawn(move || {
        let result =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || work(worker_cancel)))
                .unwrap_or_else(|_| Err(anyhow::anyhow!("update step stopped unexpectedly")));
        let _ = sender.send(result);
    });
    if let Err(error) = spawned {
        return Waited::Done(Err(anyhow::anyhow!(error).context("start update step")));
    }
    match receiver.recv_timeout(limit) {
        Ok(result) => Waited::Done(result),
        Err(RecvTimeoutError::Timeout) => {
            cancel.store(true, Ordering::Release);
            // Allow killed child processes (curl/haps) a brief grace window to exit
            // and clean up partial files before returning to the caller.
            let _ = receiver.recv_timeout(Duration::from_millis(200));
            Waited::TimedOut
        }
        Err(RecvTimeoutError::Disconnected) => Waited::TimedOut,
    }
}

enum Flow {
    Download(DownloadEvent),
    Done(anyhow::Result<IrisDesktopUpdateResult>),
}

impl Updater {
    pub(crate) fn new(
        config: UpdaterConfig,
        observer: Arc<dyn DesktopUpdateObserver>,
    ) -> Arc<Self> {
        let store = UpdateStore::new(config.state_dir.clone());
        let state = restored_state(&config, &store);
        let show_updated_notice = matches!(state.stage, DesktopUpdateStage::Updated { .. });
        let updater = Arc::new(Self {
            config,
            store,
            state: Mutex::new(state),
            observer,
        });
        if show_updated_notice {
            updater.schedule_updated_notice_clear();
        }
        updater
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn view(&self) -> DesktopUpdateView {
        let state = self.lock();
        desktop_update_view_for_platform(
            DesktopUpdateSnapshot {
                stage: state.stage.clone(),
                last_checked_secs: state.last_checked_secs,
                diagnostic: state.diagnostic.clone(),
                download_path: state
                    .download_path
                    .as_ref()
                    .map(|path| path.display().to_string()),
            },
            self.config.platform,
        )
    }

    fn schedule_updated_notice_clear(self: &Arc<Self>) {
        let duration = self.config.notice_duration;
        let weak = Arc::downgrade(self);
        let _ = thread::Builder::new()
            .name("iris-update-notice".into())
            .spawn(move || {
                thread::sleep(duration);
                let Some(this) = weak.upgrade() else {
                    return;
                };
                let changed = {
                    let mut state = this.lock();
                    if matches!(state.stage, DesktopUpdateStage::Updated { .. }) {
                        state.stage = DesktopUpdateStage::UpToDate { updated_to: None };
                        true
                    } else {
                        false
                    }
                };
                if changed {
                    this.emit();
                }
            });
    }

    fn emit(&self) {
        self.observer.desktop_update_changed(self.view());
    }

    fn show(&self, stage: DesktopUpdateStage) {
        self.lock().stage = stage;
        self.emit();
    }

    /// End a running flow with a final stage and let the buttons work again.
    fn settle(&self, stage: DesktopUpdateStage, diagnostic: Option<String>) {
        {
            let mut state = self.lock();
            state.stage = stage;
            state.activity = Activity::Idle;
            if diagnostic.is_some() {
                state.diagnostic = diagnostic;
            }
        }
        self.emit();
    }

    fn fail(&self, version: Option<String>, failure: DesktopUpdateFailure, cause: String) {
        crate::perflog!("desktop_update.failed failure={failure:?} detail={cause}");
        self.settle(
            DesktopUpdateStage::Failed {
                version,
                failure,
                context: None,
            },
            Some(cause),
        );
    }

    fn update_run(
        &self,
        on_event: Option<DownloadCallback>,
        cancel: Option<Arc<AtomicBool>>,
    ) -> UpdateRun {
        UpdateRun {
            manifest_url: self.config.manifest_url.clone(),
            on_event,
            cancel,
        }
    }

    /// Releases found through a manifest override are trusted by the person
    /// who set it; everything else must come from signed discovery.
    fn unverified(&self, result: &IrisDesktopUpdateResult) -> bool {
        let overridden = self.update_run(None, None).manifest_override().is_some();
        !overridden && (!result.verified || result.source != SECURE_SOURCE_NAME)
    }

    pub(crate) fn check(self: &Arc<Self>, manual: bool, install_when_found: bool) {
        let attempt = {
            let mut state = self.lock();
            match state.activity {
                Activity::Installing => return,
                Activity::ManualCheck {
                    install_when_found: existing,
                } => {
                    state.activity = Activity::ManualCheck {
                        install_when_found: existing || install_when_found,
                    };
                    return;
                }
                Activity::AutoCheck {
                    install_when_found: existing,
                } => {
                    let next_install = existing || install_when_found;
                    if manual {
                        state.activity = Activity::ManualCheck {
                            install_when_found: next_install,
                        };
                        state.stage = DesktopUpdateStage::Checking;
                        drop(state);
                        self.emit();
                    } else {
                        state.activity = Activity::AutoCheck {
                            install_when_found: next_install,
                        };
                    }
                    return;
                }
                Activity::Idle => {
                    state.attempt = state.attempt.wrapping_add(1);
                    state.activity = if manual {
                        Activity::ManualCheck { install_when_found }
                    } else {
                        Activity::AutoCheck { install_when_found }
                    };
                    if manual {
                        state.stage = DesktopUpdateStage::Checking;
                    }
                    state.attempt
                }
            }
        };
        if manual {
            self.emit();
        }
        let this = Arc::clone(self);
        let spawned = thread::Builder::new()
            .name("iris-update-check".into())
            .spawn(move || this.run_check(attempt));
        if let Err(error) = spawned {
            let should_fail = {
                let state = self.lock();
                state.attempt == attempt
            };
            if should_fail {
                self.fail(None, DesktopUpdateFailure::CheckFailed, error.to_string());
            }
        }
    }

    fn run_check(self: Arc<Self>, attempt: u64) {
        let manifest_url = self.config.manifest_url.clone();
        let outcome = run_with_limit(
            "iris-update-check-net",
            self.config.check_timeout,
            move |cancel| {
                let run = UpdateRun {
                    manifest_url,
                    on_event: None,
                    cancel: Some(cancel),
                };
                run_app_update(UpdateOperation::Check, UpdateSource::Auto, &run)
            },
        );
        let checked_haps_release_id = match &outcome {
            Waited::Done(Ok(result))
                if result.ok
                    && !self.unverified(result)
                    && result.verified
                    && result.source == SECURE_SOURCE_NAME
                    && version_is_newer(&result.tag, &self.config.current_version)
                    && !result.asset.is_empty() =>
            {
                super::cached_haps_release_id_for_tag(&result.tag)
            }
            _ => None,
        };
        let downloaded_same = match &outcome {
            Waited::Done(Ok(result))
                if result.ok
                    && !self.unverified(result)
                    && version_is_newer(&result.tag, &self.config.current_version)
                    && !result.asset.is_empty() =>
            {
                self.store
                    .load_download()
                    .filter(|saved| saved.version == result.tag)
                    .map(|saved| PathBuf::from(saved.path))
                    .filter(|path| path.is_file())
            }
            _ => None,
        };
        let checked_at = unix_timestamp();
        let (should_install, clear_download, haps_release_update, status_to_save) = {
            let mut state = self.lock();
            if state.attempt != attempt {
                return;
            }
            let (manual, install_when_found) = match state.activity {
                Activity::ManualCheck { install_when_found } => (true, install_when_found),
                Activity::AutoCheck { install_when_found } => (false, install_when_found),
                Activity::Idle | Activity::Installing => return,
            };
            let known = state.available.clone();
            let mut clear_download = false;
            // None = leave persisted haps release unchanged (e.g. offline check failure);
            // Some(None) = clear persisted haps release; Some(Some((v, id))) = persist.
            let mut haps_release_update: Option<Option<(String, String)>> = None;
            let (stage, check_outcome, diagnostic) = match outcome {
                Waited::TimedOut => (
                    failed(known, DesktopUpdateFailure::CheckTimedOut),
                    CheckOutcome::CheckFailed,
                    Some("update check timed out".to_string()),
                ),
                Waited::Done(Err(error)) => (
                    failed(known, DesktopUpdateFailure::CheckFailed),
                    CheckOutcome::CheckFailed,
                    Some(format!("{error:#}")),
                ),
                Waited::Done(Ok(result)) if !result.ok => (
                    failed(known, DesktopUpdateFailure::CheckFailed),
                    CheckOutcome::CheckFailed,
                    result.error.clone(),
                ),
                Waited::Done(Ok(result)) if self.unverified(&result) => {
                    state.haps_release_id = None;
                    haps_release_update = Some(None);
                    (
                        failed(None, DesktopUpdateFailure::NotVerified),
                        CheckOutcome::CheckFailed,
                        Some(format!(
                            "update came from {} without a signature",
                            result.source
                        )),
                    )
                }
                Waited::Done(Ok(result)) => {
                    let newer = version_is_newer(&result.tag, &self.config.current_version);
                    if !newer {
                        clear_download = true;
                        state.available = None;
                        state.haps_release_id = None;
                        state.download_path = None;
                        haps_release_update = Some(None);
                        let stage = match &state.stage {
                            DesktopUpdateStage::Updated { version } if !manual => {
                                DesktopUpdateStage::Updated {
                                    version: version.clone(),
                                }
                            }
                            _ => DesktopUpdateStage::UpToDate { updated_to: None },
                        };
                        (stage, CheckOutcome::UpToDate, None)
                    } else if result.asset.is_empty() {
                        state.available = None;
                        state.haps_release_id = None;
                        state.download_path = None;
                        haps_release_update = Some(None);
                        (
                            failed(Some(result.tag), DesktopUpdateFailure::NoAppForComputer),
                            CheckOutcome::CheckFailed,
                            None,
                        )
                    } else if let Some(path) = downloaded_same {
                        state.available = Some(result.tag.clone());
                        state.haps_release_id = checked_haps_release_id.clone();
                        state.download_path = Some(path);
                        haps_release_update = Some(
                            checked_haps_release_id
                                .as_ref()
                                .map(|id| (result.tag.clone(), id.clone())),
                        );
                        (
                            DesktopUpdateStage::Downloaded {
                                version: result.tag,
                            },
                            CheckOutcome::Available,
                            None,
                        )
                    } else {
                        clear_download = true;
                        state.available = Some(result.tag.clone());
                        state.haps_release_id = checked_haps_release_id.clone();
                        state.download_path = None;
                        haps_release_update = Some(
                            checked_haps_release_id
                                .as_ref()
                                .map(|id| (result.tag.clone(), id.clone())),
                        );
                        (
                            DesktopUpdateStage::Available {
                                version: result.tag,
                            },
                            CheckOutcome::Available,
                            None,
                        )
                    }
                }
            };
            let found = matches!(stage, DesktopUpdateStage::Available { .. });
            let status_to_save = SavedStatus {
                checked_at,
                outcome: check_outcome,
                version: state.available.clone(),
            };
            state.last_checked_secs = Some(checked_at);
            state.stage = stage;
            state.activity = Activity::Idle;
            if diagnostic.is_some() {
                state.diagnostic = diagnostic;
            }
            (
                found && install_when_found,
                clear_download,
                haps_release_update,
                status_to_save,
            )
        };
        if clear_download {
            self.store.clear_download();
        }
        if let Some(update) = haps_release_update {
            match update {
                Some((ver, release_id)) => {
                    save_haps_release(&self.config.state_dir, &ver, &release_id);
                }
                None => clear_saved_haps_release(&self.config.state_dir),
            }
        }
        self.store.save_status(&status_to_save);
        self.emit();
        if should_install {
            self.install();
        }
    }

    pub(crate) fn install(self: &Arc<Self>) {
        let (version, attempt) = {
            let mut state = self.lock();
            let Some(version) = state.available.clone() else {
                return;
            };
            if state.activity.is_foreground_busy() {
                return;
            }
            state.activity = Activity::Installing;
            state.attempt = state.attempt.wrapping_add(1);
            state.download_path = None;
            state.stage = DesktopUpdateStage::Fetching {
                version: version.clone(),
            };
            (version, state.attempt)
        };
        self.emit();
        let this = Arc::clone(self);
        let thread_version = version.clone();
        let spawned = thread::Builder::new()
            .name("iris-update-install".into())
            .spawn(move || this.run_install(thread_version, attempt));
        if let Err(error) = spawned {
            self.fail(
                Some(version),
                DesktopUpdateFailure::FetchFailed,
                error.to_string(),
            );
        }
    }

    fn run_install(self: Arc<Self>, version: String, attempt: u64) {
        let manifest_override = self.update_run(None, None).manifest_override();
        match select_install_route(
            manifest_override.as_deref(),
            hashtree_updater::current_haps_install(),
            hashtree_updater::is_haps_managed_install(),
        ) {
            InstallRoute::Haps(info) => {
                self.run_haps_install(version, attempt, info);
                return;
            }
            InstallRoute::HapsManagedBlocked => {
                self.fail(
                    Some(version),
                    DesktopUpdateFailure::InstallFailed,
                    "Iris Chat is managed by Haps; update it with `haps update` instead of replacing it in place.".into(),
                );
                return;
            }
            InstallRoute::Direct => {}
        }
        let is_default_subdir = self.config.download_dir == self.config.state_dir.join("downloads");
        ensure_download_dir(&self.config.download_dir, is_default_subdir);
        let staging_dir = self
            .config
            .download_dir
            .join(format!(".attempt-{}-{attempt}", std::process::id()));
        ensure_download_dir(&staging_dir, true);
        let Some((result, total)) = self.download(&version, &staging_dir) else {
            let _ = std::fs::remove_dir_all(&staging_dir);
            return;
        };
        self.show(DesktopUpdateStage::Verifying {
            version: version.clone(),
        });
        let fail = |failure, cause: String| {
            let _ = std::fs::remove_dir_all(&staging_dir);
            self.fail(Some(version.clone()), failure, cause);
        };
        if self.unverified(&result) {
            return fail(
                DesktopUpdateFailure::VerifyFailed,
                "download did not come from a signed release".into(),
            );
        }
        let Some(staged_path) = result.path.clone().map(PathBuf::from) else {
            return fail(
                DesktopUpdateFailure::VerifyFailed,
                "download has no file".into(),
            );
        };
        let app_path = self.config.app_path.clone();
        let verify_path = staged_path.clone();
        let prepared = run_with_limit("iris-update-verify", PREPARE_TIMEOUT, move |_cancel| {
            let prepared = install::prepare(&verify_path, total)?;
            install::check_signature(app_path.as_deref(), &prepared)?;
            Ok(prepared)
        });
        let mut prepared = match prepared {
            Waited::Done(Ok(prepared)) => prepared,
            Waited::Done(Err(error)) => {
                return fail(DesktopUpdateFailure::VerifyFailed, format!("{error:#}"))
            }
            Waited::TimedOut => {
                return fail(
                    DesktopUpdateFailure::VerifyFailed,
                    "checking the download took too long".into(),
                )
            }
        };
        if self.lock().attempt != attempt {
            let _ = std::fs::remove_dir_all(&staging_dir);
            return;
        }
        let verified_name = staged_path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("iris-update");
        let verified_path = self.config.download_dir.join(verified_name);
        if let Err(error) = super::replace_file_atomically(&staged_path, &verified_path) {
            return fail(DesktopUpdateFailure::InstallFailed, format!("{error:#}"));
        }
        let _ = std::fs::remove_dir_all(&staging_dir);
        prepared.set_file_path(verified_path.clone());
        self.lock().download_path = Some(verified_path.clone());
        self.show(DesktopUpdateStage::Installing {
            version: version.clone(),
        });
        let applied = install::apply(
            prepared,
            self.config.app_path.as_deref(),
            &self.config.relaunch,
        );
        let installer_path = match applied {
            Ok(Applied::Downloaded(downloaded_path)) => {
                self.store.save_download(&SavedDownload {
                    version: version.clone(),
                    path: downloaded_path.display().to_string(),
                });
                self.lock().download_path = Some(downloaded_path);
                self.settle(DesktopUpdateStage::Downloaded { version }, None);
                return;
            }
            Ok(Applied::Relaunch) => None,
            Ok(Applied::Installer(path)) => Some(path.display().to_string()),
            Err(InstallError::NoPermission(folder)) => {
                crate::perflog!("desktop_update.failed failure=NoPermission folder={folder}");
                return self.settle(
                    DesktopUpdateStage::Failed {
                        version: Some(version.clone()),
                        failure: DesktopUpdateFailure::NoPermission,
                        context: Some(folder.clone()),
                    },
                    Some(format!("no write permission in {folder}")),
                );
            }
            Err(InstallError::Failed(error)) => {
                return fail(DesktopUpdateFailure::InstallFailed, format!("{error:#}"))
            }
        };
        self.store.mark_pending(&PendingUpdate {
            version: version.clone(),
            from_version: self.config.current_version.clone(),
            started_at: unix_timestamp(),
            download_path: Some(verified_path.display().to_string()),
        });
        // Stay busy: the shell quits on this view.
        self.show(DesktopUpdateStage::Restarting {
            version: version.clone(),
            installer_path,
        });
        self.spawn_close_watchdog(attempt, version);
    }

    fn rollback_haps_if_activated(
        info: &HapsInstallInfo,
        applied: &hashtree_updater::HapsManagedUpdateResult,
        cause: String,
    ) -> String {
        if !applied.updated || applied.release_id == info.current_release_id {
            return cause;
        }
        let rb_info = info.clone();
        match run_with_limit(
            "iris-update-haps-rollback",
            HAPS_ROLLBACK_TIMEOUT,
            move |cancel| install::rollback_haps_install_cancellable(&rb_info, Some(&cancel)),
        ) {
            Waited::Done(Ok(())) => {
                crate::perflog!(
                    "desktop_update.haps.rollback ok package={} release={}",
                    info.package_identity(),
                    info.current_release_id
                );
                cause
            }
            Waited::Done(Err(rb_err)) => {
                crate::perflog!(
                    "desktop_update.haps.rollback failed package={} error={rb_err:#}",
                    info.package_identity()
                );
                format!("{cause}; rollback to {} failed: {rb_err:#}", info.current_release_id)
            }
            Waited::TimedOut => {
                crate::perflog!(
                    "desktop_update.haps.rollback timeout package={}",
                    info.package_identity()
                );
                format!("{cause}; rollback to {} timed out", info.current_release_id)
            }
        }
    }

    fn run_haps_install(self: Arc<Self>, version: String, attempt: u64, info: HapsInstallInfo) {
        let fail = |failure, cause: String| self.fail(Some(version.clone()), failure, cause);
        let release_id = super::cached_haps_release_id_for_tag(&version)
            .or_else(|| self.lock().haps_release_id.clone());
        let limit = self.config.fetch_timeout + self.config.stall_timeout;
        let run_info = info.clone();
        let applied = match run_with_limit("iris-update-haps", limit, move |cancel| {
            install::apply_haps_update_cancellable(&run_info, release_id.as_deref(), Some(&cancel))
        }) {
            Waited::Done(Ok(applied)) => applied,
            Waited::Done(Err(error)) => {
                return fail(DesktopUpdateFailure::InstallFailed, format!("{error:#}"));
            }
            Waited::TimedOut => {
                return fail(
                    DesktopUpdateFailure::FetchTimedOut,
                    "timed out waiting for Haps update".into(),
                );
            }
        };
        let Some(launch_target) = applied
            .app_path
            .clone()
            .or_else(|| applied.command_path(Some("iris-chat")).map(Path::to_path_buf))
        else {
            let cause = Self::rollback_haps_if_activated(
                &info,
                &applied,
                "Haps update succeeded but reported no launchable app path".into(),
            );
            return fail(DesktopUpdateFailure::InstallFailed, cause);
        };
        self.show(DesktopUpdateStage::Verifying {
            version: version.clone(),
        });
        let app_path = self.config.app_path.clone();
        let check_target = launch_target.clone();
        match run_with_limit("iris-update-haps-verify", PREPARE_TIMEOUT, move |_cancel| {
            #[cfg(target_os = "macos")]
            {
                install::check_existing_bundle_signature(app_path.as_deref(), &check_target)
            }
            #[cfg(not(target_os = "macos"))]
            {
                let _ = app_path;
                anyhow::ensure!(
                    check_target.is_file(),
                    "updated executable missing at {}",
                    check_target.display()
                );
                Ok(())
            }
        }) {
            Waited::Done(Ok(())) => {}
            Waited::Done(Err(error)) => {
                let cause = Self::rollback_haps_if_activated(&info, &applied, format!("{error:#}"));
                return fail(DesktopUpdateFailure::VerifyFailed, cause);
            }
            Waited::TimedOut => {
                let cause = Self::rollback_haps_if_activated(
                    &info,
                    &applied,
                    "checking the updated app took too long".into(),
                );
                return fail(DesktopUpdateFailure::VerifyFailed, cause);
            }
        }
        self.show(DesktopUpdateStage::Installing {
            version: version.clone(),
        });
        if let Err(error) = install::relaunch_haps_target(&self.config.relaunch, &launch_target) {
            let cause = Self::rollback_haps_if_activated(&info, &applied, format!("{error:#}"));
            return fail(DesktopUpdateFailure::InstallFailed, cause);
        }
        self.store.mark_pending(&PendingUpdate {
            version: version.clone(),
            from_version: self.config.current_version.clone(),
            started_at: unix_timestamp(),
            download_path: Some(launch_target.display().to_string()),
        });
        self.show(DesktopUpdateStage::Restarting {
            version: version.clone(),
            installer_path: None,
        });
        self.spawn_close_watchdog(attempt, version);
    }

    fn spawn_close_watchdog(self: &Arc<Self>, attempt: u64, version: String) {
        let timeout = self.config.close_timeout;
        let weak = Arc::downgrade(self);
        let _ = thread::Builder::new()
            .name("iris-update-close-watch".into())
            .spawn(move || {
                thread::sleep(timeout);
                let Some(this) = weak.upgrade() else {
                    return;
                };
                let should_emit = {
                    let mut state = this.lock();
                    if state.attempt == attempt
                        && matches!(state.stage, DesktopUpdateStage::Restarting { .. })
                    {
                        this.store.clear_pending();
                        let cause = format!(
                            "Iris Chat was still running {}s after starting the update",
                            timeout.as_secs()
                        );
                        crate::perflog!(
                            "desktop_update.failed failure={:?} detail={cause}",
                            DesktopUpdateFailure::DidNotClose
                        );
                        state.stage = DesktopUpdateStage::Failed {
                            version: Some(version),
                            failure: DesktopUpdateFailure::DidNotClose,
                            context: None,
                        };
                        state.activity = Activity::Idle;
                        state.diagnostic = Some(cause);
                        true
                    } else {
                        false
                    }
                };
                if should_emit {
                    this.emit();
                }
            });
    }

    /// Fetch and download with progress. Returns None after reporting a
    /// failure or timeout.
    fn download(
        &self,
        version: &str,
        target_dir: &Path,
    ) -> Option<(IrisDesktopUpdateResult, Option<u64>)> {
        let cancel = Arc::new(AtomicBool::new(false));
        let (sender, receiver) = mpsc::channel::<Flow>();
        let events = Mutex::new(sender.clone());
        let on_event: DownloadCallback = Arc::new(move |event| {
            if let Ok(events) = events.lock() {
                let _ = events.send(Flow::Download(event));
            }
        });
        let run = self.update_run(Some(on_event), Some(Arc::clone(&cancel)));
        let download_dir = target_dir.to_path_buf();
        let cleanup_dir = target_dir.to_path_buf();
        let cleanup_cancel = Arc::clone(&cancel);
        let spawned = thread::Builder::new()
            .name("iris-update-download".into())
            .spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    run_app_update(
                        UpdateOperation::Download {
                            download_dir: Some(download_dir),
                        },
                        UpdateSource::Auto,
                        &run,
                    )
                }))
                .unwrap_or_else(|_| Err(anyhow::anyhow!("download stopped unexpectedly")));
                if cleanup_cancel.load(Ordering::Acquire) {
                    let _ = std::fs::remove_dir_all(&cleanup_dir);
                }
                let _ = sender.send(Flow::Done(result));
            });
        let failed = |failure, cause: String| {
            cancel.store(true, Ordering::Release);
            // Allow a cancelled curl/worker a short window to terminate and reap.
            let deadline = Instant::now() + Duration::from_millis(150);
            while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
                match receiver.recv_timeout(remaining) {
                    Ok(Flow::Done(_)) | Err(_) => break,
                    Ok(Flow::Download(_)) => continue,
                }
            }
            self.fail(Some(version.to_string()), failure, cause);
            None
        };
        if let Err(error) = spawned {
            return failed(DesktopUpdateFailure::FetchFailed, error.to_string());
        }
        let mut started = false;
        let mut total = None;
        let mut downloaded = 0u64;
        let mut last_shown = Instant::now() - PROGRESS_INTERVAL;
        loop {
            let limit = if started {
                self.config.stall_timeout
            } else {
                self.config.fetch_timeout
            };
            let event = match receiver.recv_timeout(limit) {
                Ok(event) => event,
                Err(RecvTimeoutError::Timeout) if started => {
                    return failed(
                        DesktopUpdateFailure::DownloadStalled,
                        format!("no data for {}s after {downloaded} bytes", limit.as_secs()),
                    )
                }
                Err(RecvTimeoutError::Timeout) => {
                    return failed(
                        DesktopUpdateFailure::FetchTimedOut,
                        format!("no download started within {}s", limit.as_secs()),
                    )
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return failed(
                        DesktopUpdateFailure::FetchFailed,
                        "download stopped unexpectedly".into(),
                    )
                }
            };
            match event {
                Flow::Download(DownloadEvent::Started { content_length }) => {
                    started = true;
                    total = content_length;
                    downloaded = 0;
                }
                Flow::Download(DownloadEvent::Progress { downloaded: d, .. }) => {
                    started = true;
                    downloaded = d;
                    if last_shown.elapsed() < PROGRESS_INTERVAL {
                        continue;
                    }
                }
                Flow::Download(DownloadEvent::Finished { total: done }) => {
                    downloaded = done;
                }
                Flow::Done(Ok(result)) if result.ok => return Some((result, total)),
                Flow::Done(Ok(result)) => {
                    let cause = result.error.unwrap_or_default();
                    return failed(download_failure(started), cause);
                }
                Flow::Done(Err(error)) => {
                    return failed(download_failure(started), format!("{error:#}"));
                }
            }
            last_shown = Instant::now();
            self.show(DesktopUpdateStage::Downloading {
                version: version.to_string(),
                downloaded_bytes: downloaded,
                total_bytes: total,
            });
        }
    }

    pub(crate) fn perform_action(self: &Arc<Self>) {
        enum Action {
            None,
            Install,
            RetryCheck,
            ShowDownload {
                version: String,
                path: Option<PathBuf>,
            },
        }
        let action = {
            let state = self.lock();
            if state.activity.is_foreground_busy() {
                Action::None
            } else if let DesktopUpdateStage::Downloaded { version } = &state.stage {
                Action::ShowDownload {
                    version: version.clone(),
                    path: state.download_path.clone(),
                }
            } else if state.available.is_some() {
                Action::Install
            } else if matches!(
                state.stage,
                DesktopUpdateStage::Failed { failure, .. }
                    if !matches!(failure, DesktopUpdateFailure::NoAppForComputer)
            ) {
                Action::RetryCheck
            } else {
                Action::None
            }
        };
        match action {
            Action::None => {}
            Action::Install => self.install(),
            Action::RetryCheck => self.check(true, false),
            Action::ShowDownload { version, path } => match path {
                Some(path) => self.run_open_async(Some(version), OpenRequest::Reveal(path)),
                None => self.fail(
                    Some(version),
                    DesktopUpdateFailure::ShowFailed,
                    "downloaded update path is missing".into(),
                ),
            },
        }
    }

    pub(crate) fn perform_secondary_action(self: &Arc<Self>) {
        let (version, request) = {
            let state = self.lock();
            if state.activity.is_foreground_busy() {
                return;
            }
            let DesktopUpdateStage::Failed {
                version, failure, ..
            } = &state.stage
            else {
                return;
            };
            let has_download = state.download_path.is_some();
            let (fallback, _) = fallback_action(*failure, self.config.platform, has_download);
            let request = match (fallback, state.download_path.clone()) {
                (FallbackAction::DownloadPage, _) => OpenRequest::Url(RELEASES_URL.to_string()),
                (FallbackAction::ShowFile, Some(path)) => OpenRequest::Reveal(path),
                (FallbackAction::OpenInstaller, Some(path)) => OpenRequest::Installer(path),
                (_, None) => OpenRequest::Url(RELEASES_URL.to_string()),
            };
            (version.clone(), request)
        };
        self.run_open_async(version, request);
    }

    fn run_open_async(self: &Arc<Self>, version: Option<String>, request: OpenRequest) {
        let this = Arc::clone(self);
        let thread_version = version.clone();
        let spawned = thread::Builder::new()
            .name("iris-update-open".into())
            .spawn(move || {
                let result = match &this.config.open_handler {
                    Some(handler) => handler(request),
                    None => match request {
                        OpenRequest::Url(url) => install::open_url(&url),
                        OpenRequest::Reveal(path) => install::reveal(&path),
                        OpenRequest::Installer(path) => install::open_installer(&path),
                    },
                };
                if let Err(error) = result {
                    let should_emit = {
                        let mut state = this.lock();
                        if !state.activity.is_foreground_busy() {
                            let cause = format!("{error:#}");
                            crate::perflog!(
                                "desktop_update.failed failure={:?} detail={cause}",
                                DesktopUpdateFailure::ShowFailed
                            );
                            state.attempt = state.attempt.wrapping_add(1);
                            state.activity = Activity::Idle;
                            state.stage = DesktopUpdateStage::Failed {
                                version: thread_version,
                                failure: DesktopUpdateFailure::ShowFailed,
                                context: None,
                            };
                            state.diagnostic = Some(cause);
                            true
                        } else {
                            false
                        }
                    };
                    if should_emit {
                        this.emit();
                    }
                }
            });
        if let Err(error) = spawned {
            self.fail(version, DesktopUpdateFailure::ShowFailed, error.to_string());
        }
    }

    pub(crate) fn installer_failed(&self, reason: String) {
        let version = match &self.lock().stage {
            DesktopUpdateStage::Restarting { version, .. } => version.clone(),
            _ => return,
        };
        self.store.clear_pending();
        self.settle(
            DesktopUpdateStage::Failed {
                version: Some(version),
                failure: DesktopUpdateFailure::InstallerDidNotStart,
                context: Some(reason.clone()),
            },
            Some(reason),
        );
    }
}

fn ensure_download_dir(download_dir: &Path, is_default_subdir: bool) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        if let Some(parent) = download_dir.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        let _ = builder.create(download_dir);
        if is_default_subdir {
            let _ = std::fs::set_permissions(download_dir, std::fs::Permissions::from_mode(0o700));
        }
    }
    #[cfg(not(unix))]
    {
        let _ = is_default_subdir;
        let _ = std::fs::create_dir_all(download_dir);
    }
}

fn failed(version: Option<String>, failure: DesktopUpdateFailure) -> DesktopUpdateStage {
    DesktopUpdateStage::Failed {
        version,
        failure,
        context: None,
    }
}

fn download_failure(started: bool) -> DesktopUpdateFailure {
    if started {
        DesktopUpdateFailure::DownloadFailed
    } else {
        DesktopUpdateFailure::FetchFailed
    }
}

/// What to show when the app starts: the result of an update that was
/// started before the restart, else a remembered download, else the last check.
fn restored_state(config: &UpdaterConfig, store: &UpdateStore) -> State {
    let mut state = State {
        stage: DesktopUpdateStage::Idle,
        available: None,
        haps_release_id: None,
        download_path: None,
        last_checked_secs: None,
        diagnostic: None,
        activity: Activity::Idle,
        attempt: 0,
    };
    if let Some(saved) = store.load_status() {
        state.last_checked_secs = Some(saved.checked_at);
        let still_newer = saved
            .version
            .as_deref()
            .filter(|version| version_is_newer(version, &config.current_version));
        state.stage = match (saved.outcome, still_newer) {
            (CheckOutcome::Available, Some(version)) => {
                state.available = Some(version.to_string());
                state.haps_release_id = load_saved_haps_release(&config.state_dir, version);
                DesktopUpdateStage::Available {
                    version: version.to_string(),
                }
            }
            (CheckOutcome::CheckFailed, _) => failed(None, DesktopUpdateFailure::CheckFailed),
            _ => DesktopUpdateStage::UpToDate { updated_to: None },
        };
    }
    if let Some(saved_download) = store.load_download() {
        let download_path = PathBuf::from(&saved_download.path);
        if version_is_newer(&saved_download.version, &config.current_version)
            && download_path.is_file()
        {
            state.available = Some(saved_download.version.clone());
            state.haps_release_id =
                load_saved_haps_release(&config.state_dir, &saved_download.version);
            state.download_path = Some(download_path);
            state.stage = DesktopUpdateStage::Downloaded {
                version: saved_download.version,
            };
        } else {
            store.clear_download();
        }
    }
    if let Some(pending) = store.take_pending(unix_timestamp()) {
        if version_is_newer(&pending.version, &config.current_version) {
            state.available = Some(pending.version.clone());
            state.haps_release_id = load_saved_haps_release(&config.state_dir, &pending.version);
            state.download_path = pending
                .download_path
                .map(PathBuf::from)
                .filter(|path| path.exists());
            state.diagnostic = Some(format!(
                "still on {} after installing {}",
                config.current_version, pending.version
            ));
            state.stage = DesktopUpdateStage::Failed {
                version: Some(pending.version),
                failure: DesktopUpdateFailure::DidNotFinish,
                context: Some(format!("v{}", config.current_version)),
            };
        } else {
            store.clear_download();
            clear_saved_haps_release(&config.state_dir);
            state.available = None;
            state.haps_release_id = None;
            state.download_path = None;
            state.stage = DesktopUpdateStage::Updated {
                version: pending.version,
            };
        }
    }
    state
}

#[cfg(test)]
#[path = "flow_tests.rs"]
mod tests;

#[cfg(test)]
mod haps_and_retry_tests {
    use super::*;

    #[test]
    fn haps_release_pinning_persists_across_restart_and_install_route_honors_guards() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("state");
        let store = UpdateStore::new(state_dir.clone());
        let pinned_id = "ab".repeat(32);

        store.save_status(&SavedStatus {
            checked_at: unix_timestamp(),
            outcome: CheckOutcome::Available,
            version: Some("v2099.1.1".to_string()),
        });
        save_haps_release(&state_dir, "v2099.1.1", &pinned_id);

        let config = UpdaterConfig::production(state_dir.clone(), None);
        let mut config = UpdaterConfig {
            current_version: "2026.11.1".to_string(),
            ..config
        };
        let restored = restored_state(&config, &store);
        assert_eq!(restored.available.as_deref(), Some("v2099.1.1"));
        assert_eq!(restored.haps_release_id.as_deref(), Some(pinned_id.as_str()));

        // Mismatched version must NOT reuse a stale release ID.
        assert!(load_saved_haps_release(&state_dir, "v2099.2.0").is_none());

        // Completing the update clears the saved Haps release ID.
        store.mark_pending(&PendingUpdate {
            version: "v2099.1.1".to_string(),
            from_version: "2026.11.1".to_string(),
            started_at: unix_timestamp(),
            download_path: None,
        });
        config.current_version = "2099.1.1".to_string();
        let after_update = restored_state(&config, &store);
        assert!(after_update.haps_release_id.is_none());
        assert!(!state_dir.join(HAPS_RELEASE_FILE).exists());

        // Route selection honors manifest override AND prevents HAPS_MANAGED_PACKAGE
        // from ever falling through to in-place replacement.
        let info = HapsInstallInfo {
            home: dir.path().join("haps"),
            publisher_hex: "aa".repeat(32),
            package: "iris-chat".to_string(),
            current_release_id: "11".repeat(32),
        };
        assert_eq!(
            select_install_route(Some("file:///tmp/release.json"), Some(info.clone()), true),
            InstallRoute::Direct
        );
        assert_eq!(
            select_install_route(None, Some(info.clone()), true),
            InstallRoute::Haps(info)
        );
        assert_eq!(
            select_install_route(None, None, true),
            InstallRoute::HapsManagedBlocked
        );
        assert_eq!(
            select_install_route(None, None, false),
            InstallRoute::Direct
        );
    }
}
