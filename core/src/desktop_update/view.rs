//! What the desktop shells show for an update. Every word lives here so the
//! macOS, Windows and Linux shells only render the view they are given.

pub const RELEASES_URL: &str = "https://github.com/irislib/iris-chat-rs/releases/latest";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DesktopPlatform {
    Macos,
    Windows,
    Linux,
}

impl DesktopPlatform {
    pub const fn current() -> Self {
        if cfg!(target_os = "macos") {
            Self::Macos
        } else if cfg!(target_os = "windows") {
            Self::Windows
        } else {
            Self::Linux
        }
    }
}

pub(crate) fn install_label(platform: DesktopPlatform) -> &'static str {
    match platform {
        DesktopPlatform::Linux => "Download update",
        DesktopPlatform::Macos | DesktopPlatform::Windows => "Install",
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FallbackAction {
    DownloadPage,
    ShowFile,
    OpenInstaller,
}

/// Coarse step for shells that pick an icon or a layout per step.
#[derive(uniffi::Enum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum DesktopUpdateStep {
    Idle,
    Checking,
    UpToDate,
    Available,
    Fetching,
    Downloading,
    Verifying,
    Installing,
    Restarting,
    /// Linux stops here after verifying the downloaded package.
    Downloaded,
    /// Brief post-restart confirmation banner.
    Updated,
    Failed,
}

/// Why an update stopped. Each one has its own plain message.
#[derive(uniffi::Enum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum DesktopUpdateFailure {
    CheckFailed,
    CheckTimedOut,
    NotVerified,
    NoAppForComputer,
    FetchFailed,
    FetchTimedOut,
    DownloadFailed,
    DownloadStalled,
    VerifyFailed,
    InstallFailed,
    NoPermission,
    InstallerDidNotStart,
    DidNotClose,
    DidNotFinish,
    ShowFailed,
}

impl DesktopUpdateFailure {
    /// Failures that happened while installing; Retry installs again.
    pub(crate) fn during_install(self) -> bool {
        !matches!(
            self,
            Self::CheckFailed | Self::CheckTimedOut | Self::NotVerified | Self::NoAppForComputer
        )
    }
}

#[derive(uniffi::Enum, Clone, Debug, PartialEq, Eq)]
pub enum DesktopUpdateStage {
    Idle,
    Checking,
    UpToDate {
        updated_to: Option<String>,
    },
    Available {
        version: String,
    },
    Fetching {
        version: String,
    },
    Downloading {
        version: String,
        downloaded_bytes: u64,
        total_bytes: Option<u64>,
    },
    Verifying {
        version: String,
    },
    Installing {
        version: String,
    },
    Restarting {
        version: String,
        installer_path: Option<String>,
    },
    Downloaded {
        version: String,
    },
    Updated {
        version: String,
    },
    Failed {
        /// The update that was found or being installed, if any.
        version: Option<String>,
        failure: DesktopUpdateFailure,
        /// Plain detail such as the installed version or the folder name.
        context: Option<String>,
    },
}

#[derive(uniffi::Record, Clone, Debug, PartialEq)]
pub struct DesktopUpdateSnapshot {
    pub stage: DesktopUpdateStage,
    pub last_checked_secs: Option<u64>,
    /// Raw cause for support logs. Never shown as the message.
    pub diagnostic: Option<String>,
    /// The verified download file path, if one exists.
    #[uniffi(default = None)]
    pub download_path: Option<String>,
}

#[derive(uniffi::Record, Clone, Debug, PartialEq)]
pub struct DesktopUpdateView {
    pub step: DesktopUpdateStep,
    /// The update's version tag, empty when none is known.
    pub version: String,
    /// One short line: what is happening now, or what went wrong.
    pub status: String,
    /// Optional second line: progress in bytes, or what to do next.
    pub detail: Option<String>,
    /// 0.0 to 1.0 while the size is known; None for an indeterminate step.
    pub progress: Option<f64>,
    /// A step is running: show a spinner or bar and disable the buttons.
    pub busy: bool,
    /// Label for the primary button, such as "Install", "Download update", "Show download", or "Retry".
    pub action_label: Option<String>,
    /// Show the update strip above the chats.
    pub show_banner: bool,
    pub can_check: bool,
    /// The shell must quit now so the update can finish.
    pub quit_to_finish: bool,
    /// Windows: start this installer before quitting.
    pub installer_path: Option<String>,
    pub last_checked_secs: Option<u64>,
    pub diagnostic: Option<String>,
    /// Label for the fallback button on failure: "Download page", "Show in Finder", or "Open installer".
    #[uniffi(default = None)]
    pub secondary_action_label: Option<String>,
    /// The verified download file path, if one exists.
    #[uniffi(default = None)]
    pub download_path: Option<String>,
}

const APP_NAME: &str = "Iris Chat";

/// Turn a state into words. Shells call this only for previews and tests;
/// a running updater sends finished views to its observer.
#[uniffi::export]
pub fn desktop_update_view(snapshot: DesktopUpdateSnapshot) -> DesktopUpdateView {
    desktop_update_view_for_platform(snapshot, DesktopPlatform::current())
}

pub(crate) fn desktop_update_view_for_platform(
    snapshot: DesktopUpdateSnapshot,
    platform: DesktopPlatform,
) -> DesktopUpdateView {
    let DesktopUpdateSnapshot {
        stage,
        last_checked_secs,
        diagnostic,
        download_path,
    } = snapshot;
    let download_path = download_path.filter(|path| !path.trim().is_empty());
    let mut view = DesktopUpdateView {
        step: DesktopUpdateStep::Idle,
        version: String::new(),
        status: String::new(),
        detail: None,
        progress: None,
        busy: false,
        action_label: None,
        show_banner: false,
        can_check: true,
        quit_to_finish: false,
        installer_path: None,
        last_checked_secs,
        diagnostic,
        secondary_action_label: None,
        download_path,
    };
    match stage {
        DesktopUpdateStage::Idle => {}
        DesktopUpdateStage::Checking => {
            view.step = DesktopUpdateStep::Checking;
            view.status = "Checking for updates…".into();
            view.busy = true;
        }
        DesktopUpdateStage::UpToDate { updated_to } => {
            view.step = DesktopUpdateStep::UpToDate;
            view.status = match updated_to {
                Some(version) => format!("Updated to {version}"),
                None => "Up to date".into(),
            };
        }
        DesktopUpdateStage::Available { version } => {
            view.step = DesktopUpdateStep::Available;
            view.status = format!("Update {version} available");
            view.action_label = Some(install_label(platform).into());
            view.show_banner = true;
            view.version = version;
        }
        DesktopUpdateStage::Fetching { version } => {
            view.step = DesktopUpdateStep::Fetching;
            view.status = format!("Finding update {version}…");
            busy_banner(&mut view, version);
        }
        DesktopUpdateStage::Downloading {
            version,
            downloaded_bytes,
            total_bytes,
        } => {
            view.step = DesktopUpdateStep::Downloading;
            match total_bytes.filter(|total| *total > 0) {
                Some(total) => {
                    let done = downloaded_bytes.min(total);
                    let fraction = (done as f64 / total as f64).clamp(0.0, 1.0);
                    view.progress = Some(fraction);
                    view.status = format!("Downloading {version}… {:.0}%", fraction * 100.0);
                    view.detail = Some(format!("{} of {}", megabytes(done), megabytes(total)));
                }
                None => {
                    view.status = format!("Downloading {version}… {}", megabytes(downloaded_bytes));
                    view.detail = None;
                }
            }
            busy_banner(&mut view, version);
        }
        DesktopUpdateStage::Verifying { version } => {
            view.step = DesktopUpdateStep::Verifying;
            view.status = "Checking the download…".into();
            view.progress = Some(1.0);
            busy_banner(&mut view, version);
        }
        DesktopUpdateStage::Installing { version } => {
            view.step = DesktopUpdateStep::Installing;
            view.status = format!("Installing {version}…");
            busy_banner(&mut view, version);
        }
        DesktopUpdateStage::Restarting {
            version,
            installer_path,
        } => {
            view.step = DesktopUpdateStep::Restarting;
            if installer_path.is_some() {
                view.status = "Opening the installer…".into();
                view.detail = Some(format!("{APP_NAME} closes while the update installs."));
            } else {
                view.status = format!("Restarting {APP_NAME}…");
            }
            view.installer_path = installer_path;
            view.quit_to_finish = true;
            busy_banner(&mut view, version);
        }
        DesktopUpdateStage::Downloaded { version } => {
            view.step = DesktopUpdateStep::Downloaded;
            view.status = format!("{version} is downloaded. Install it from the file.");
            view.action_label = Some("Show download".into());
            view.show_banner = true;
            view.can_check = true;
            view.busy = false;
            view.version = version;
        }
        DesktopUpdateStage::Updated { version } => {
            view.step = DesktopUpdateStep::Updated;
            view.status = format!("Updated to {version}");
            view.show_banner = true;
            view.can_check = true;
            view.busy = false;
            view.version = version;
        }
        DesktopUpdateStage::Failed {
            version,
            failure,
            context,
        } => {
            view.step = DesktopUpdateStep::Failed;
            let (status, detail) = failure_words(failure, version.as_deref(), context.as_deref());
            view.status = status;
            view.detail = detail;
            view.action_label = match failure {
                DesktopUpdateFailure::NoAppForComputer => None,
                // A newer check failed but the verified update is still here.
                _ if !failure.during_install() && version.is_some() => {
                    Some(install_label(platform).into())
                }
                _ => Some("Retry".into()),
            };
            let has_download = view.download_path.is_some();
            let (_, fallback_label) = fallback_action(failure, platform, has_download);
            view.secondary_action_label = Some(fallback_label.into());
            view.show_banner = failure.during_install() || version.is_some();
            view.version = version.unwrap_or_default();
        }
    }
    view
}

pub(crate) fn fallback_action(
    failure: DesktopUpdateFailure,
    platform: DesktopPlatform,
    has_download: bool,
) -> (FallbackAction, &'static str) {
    if !has_download
        || matches!(
            failure,
            DesktopUpdateFailure::VerifyFailed
                | DesktopUpdateFailure::ShowFailed
                | DesktopUpdateFailure::CheckFailed
                | DesktopUpdateFailure::CheckTimedOut
                | DesktopUpdateFailure::NotVerified
                | DesktopUpdateFailure::NoAppForComputer
        )
    {
        return (FallbackAction::DownloadPage, "Download page");
    }
    match platform {
        DesktopPlatform::Macos => (FallbackAction::ShowFile, "Show in Finder"),
        DesktopPlatform::Windows => (FallbackAction::OpenInstaller, "Open installer"),
        DesktopPlatform::Linux => (FallbackAction::DownloadPage, "Download page"),
    }
}

fn busy_banner(view: &mut DesktopUpdateView, version: String) {
    view.busy = true;
    view.can_check = false;
    view.show_banner = true;
    view.version = version;
}

fn failure_words(
    failure: DesktopUpdateFailure,
    version: Option<&str>,
    context: Option<&str>,
) -> (String, Option<String>) {
    let connection = "Check your connection and try again.";
    let (status, detail): (String, Option<String>) = match failure {
        DesktopUpdateFailure::CheckFailed => {
            ("Couldn’t check for updates".into(), Some(connection.into()))
        }
        DesktopUpdateFailure::CheckTimedOut => (
            "Couldn’t check for updates".into(),
            Some(format!("The update servers didn’t answer. {connection}")),
        ),
        DesktopUpdateFailure::NotVerified => (
            "Update could not be verified".into(),
            Some("Nothing was downloaded.".into()),
        ),
        DesktopUpdateFailure::NoAppForComputer => (
            match version {
                Some(version) => format!("Update {version} has no app for this computer"),
                None => "This update has no app for this computer".into(),
            },
            None,
        ),
        DesktopUpdateFailure::FetchFailed => {
            ("Couldn’t get the update".into(), Some(connection.into()))
        }
        DesktopUpdateFailure::FetchTimedOut => (
            "Couldn’t get the update".into(),
            Some(format!("The update servers didn’t answer. {connection}")),
        ),
        DesktopUpdateFailure::DownloadFailed => (
            "Couldn’t download the update".into(),
            Some(connection.into()),
        ),
        DesktopUpdateFailure::DownloadStalled => (
            "The download stopped".into(),
            Some(format!("No data arrived for a while. {connection}")),
        ),
        DesktopUpdateFailure::VerifyFailed => (
            "The download was damaged".into(),
            Some("Nothing was installed. Try again.".into()),
        ),
        DesktopUpdateFailure::InstallFailed => (
            "Couldn’t install the update".into(),
            Some(format!("{APP_NAME} was not changed. Try again.")),
        ),
        DesktopUpdateFailure::NoPermission => (
            format!("Couldn’t replace {APP_NAME}"),
            Some(match context {
                Some(folder) => format!("No permission to change apps in {folder}."),
                None => "No permission to change the app's folder.".into(),
            }),
        ),
        DesktopUpdateFailure::InstallerDidNotStart => (
            "The installer didn’t start".into(),
            Some(context.map_or_else(|| "Try again.".into(), str::to_owned)),
        ),
        DesktopUpdateFailure::DidNotClose => (
            format!("{APP_NAME} didn’t close"),
            Some("The update couldn’t finish. Try again.".into()),
        ),
        DesktopUpdateFailure::DidNotFinish => (
            "The update didn’t finish".into(),
            Some(match context {
                Some(current) => format!("{APP_NAME} is still on {current}. Try again."),
                None => "Try again.".into(),
            }),
        ),
        DesktopUpdateFailure::ShowFailed => (
            "Couldn’t open the download folder".into(),
            Some(
                context
                    .filter(|value| !value.trim().is_empty())
                    .map_or_else(|| "Open it manually or try again.".into(), str::to_owned),
            ),
        ),
    };
    (status, detail)
}

fn megabytes(bytes: u64) -> String {
    let mb = bytes as f64 / 1_000_000.0;
    if mb < 10.0 {
        format!("{mb:.1} MB")
    } else {
        format!("{mb:.0} MB")
    }
}
