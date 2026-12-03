use std::fs;

use super::install::{self, Applied, Prepared, Relaunch};
use super::view::{
    desktop_update_view_for_platform, DesktopPlatform, DesktopUpdateFailure, DesktopUpdateSnapshot,
    DesktopUpdateStage, DesktopUpdateStep,
};

const TAG: &str = "v2099.1.1";

#[test]
fn platform_views_match_macos_windows_and_linux_wording_and_fallbacks() {
    let render = |stage, download_path: Option<&str>, platform| {
        desktop_update_view_for_platform(
            DesktopUpdateSnapshot {
                stage,
                last_checked_secs: None,
                diagnostic: None,
                download_path: download_path.map(str::to_owned),
            },
            platform,
        )
    };

    for (platform, expected_install) in [
        (DesktopPlatform::Macos, "Install"),
        (DesktopPlatform::Windows, "Install"),
        (DesktopPlatform::Linux, "Download update"),
    ] {
        let avail = render(
            DesktopUpdateStage::Available {
                version: TAG.into(),
            },
            None,
            platform,
        );
        assert_eq!(avail.action_label.as_deref(), Some(expected_install));
        assert!(avail.show_banner && avail.detail.is_none());

        let check_err_with_known = render(
            DesktopUpdateStage::Failed {
                version: Some(TAG.into()),
                failure: DesktopUpdateFailure::CheckFailed,
                context: None,
            },
            Some("/tmp/pkg"),
            platform,
        );
        assert_eq!(
            check_err_with_known.action_label.as_deref(),
            Some(expected_install)
        );
        assert_eq!(
            check_err_with_known.secondary_action_label.as_deref(),
            Some("Download page")
        );
    }

    let downloaded = render(
        DesktopUpdateStage::Downloaded {
            version: TAG.into(),
        },
        Some("/tmp/iris.deb"),
        DesktopPlatform::Linux,
    );
    assert_eq!(downloaded.step, DesktopUpdateStep::Downloaded);
    assert_eq!(
        downloaded.status,
        "v2099.1.1 is downloaded. Install it from the file."
    );
    assert_eq!(downloaded.action_label.as_deref(), Some("Show download"));
    assert_eq!(downloaded.download_path.as_deref(), Some("/tmp/iris.deb"));
    assert!(downloaded.show_banner && downloaded.can_check && !downloaded.busy);

    let updated = render(
        DesktopUpdateStage::Updated {
            version: TAG.into(),
        },
        None,
        DesktopPlatform::Macos,
    );
    assert_eq!(updated.step, DesktopUpdateStep::Updated);
    assert_eq!(updated.status, "Updated to v2099.1.1");
    assert!(updated.show_banner && updated.can_check && !updated.busy);
    assert!(updated.action_label.is_none());

    let did_not_close = render(
        DesktopUpdateStage::Failed {
            version: Some(TAG.into()),
            failure: DesktopUpdateFailure::DidNotClose,
            context: None,
        },
        Some("/tmp/iris.app.tar.gz"),
        DesktopPlatform::Macos,
    );
    assert_eq!(did_not_close.status, "Iris Chat didn’t close");
    assert_eq!(
        did_not_close.detail.as_deref(),
        Some("The update couldn’t finish. Try again.")
    );
    assert_eq!(did_not_close.action_label.as_deref(), Some("Retry"));
    assert_eq!(
        did_not_close.secondary_action_label.as_deref(),
        Some("Show in Finder")
    );

    let win_did_not_close = render(
        DesktopUpdateStage::Failed {
            version: Some(TAG.into()),
            failure: DesktopUpdateFailure::DidNotClose,
            context: None,
        },
        Some("C:\\iris-setup.exe"),
        DesktopPlatform::Windows,
    );
    assert_eq!(
        win_did_not_close.secondary_action_label.as_deref(),
        Some("Open installer")
    );

    let linux_install_err = render(
        DesktopUpdateStage::Failed {
            version: Some(TAG.into()),
            failure: DesktopUpdateFailure::InstallFailed,
            context: None,
        },
        Some("/tmp/iris.AppImage"),
        DesktopPlatform::Linux,
    );
    assert_eq!(
        linux_install_err.secondary_action_label.as_deref(),
        Some("Download page")
    );

    for failure in [
        DesktopUpdateFailure::VerifyFailed,
        DesktopUpdateFailure::ShowFailed,
        DesktopUpdateFailure::CheckFailed,
        DesktopUpdateFailure::CheckTimedOut,
        DesktopUpdateFailure::NotVerified,
        DesktopUpdateFailure::NoAppForComputer,
    ] {
        let view = render(
            DesktopUpdateStage::Failed {
                version: Some(TAG.into()),
                failure,
                context: None,
            },
            Some("/tmp/file"),
            DesktopPlatform::Macos,
        );
        assert_eq!(
            view.secondary_action_label.as_deref(),
            Some("Download page"),
            "{failure:?}"
        );
    }

    let show_failed = render(
        DesktopUpdateStage::Failed {
            version: Some(TAG.into()),
            failure: DesktopUpdateFailure::ShowFailed,
            context: None,
        },
        Some("/tmp/iris.deb"),
        DesktopPlatform::Linux,
    );
    assert_eq!(show_failed.status, "Couldn’t open the download folder");
    assert_eq!(
        show_failed.detail.as_deref(),
        Some("Open it manually or try again.")
    );
}

#[test]
fn linux_and_windows_package_magic_verification() {
    let dir = tempfile::tempdir().unwrap();
    let write = |name: &str, bytes: &[u8]| {
        let path = dir.path().join(name);
        fs::write(&path, bytes).unwrap();
        path
    };

    assert!(install::verify_linux_package(&write("iris.deb", b"!<arch>\nrest")).is_ok());
    assert!(install::verify_linux_package(&write("iris.tar.gz", &[0x1f, 0x8b, 0x08])).is_ok());
    assert!(install::verify_linux_package(&write("iris.tgz", &[0x1f, 0x8b, 0x08])).is_ok());
    assert!(
        install::verify_linux_package(&write("iris.rpm", &[0xed, 0xab, 0xee, 0xdb, 0x00])).is_ok()
    );
    assert!(
        install::verify_linux_package(&write("iris.tar.zst", &[0x28, 0xb5, 0x2f, 0xfd, 0x00]))
            .is_ok()
    );
    let appimage = write("Iris.AppImage", b"\x7fELFmore");
    assert!(install::verify_linux_package(&appimage).is_ok());

    assert!(install::verify_linux_package(&write("bad.deb", b"not a deb")).is_err());
    assert!(install::verify_linux_package(&write("bad.tar.gz", b"PK\x03\x04")).is_err());
    assert!(install::verify_linux_package(&write("bad.AppImage", b"#!/bin/sh")).is_err());
    assert!(install::verify_linux_package(&write("short.rpm", &[0xed, 0xab])).is_err());
    assert!(install::verify_linux_package(&write("notes.txt", b"hello")).is_err());

    let applied = install::apply(
        Prepared::Package(appimage.clone()),
        None,
        &Relaunch::default(),
    )
    .unwrap();
    assert!(matches!(applied, Applied::Downloaded(p) if p == appimage));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&appimage).unwrap().permissions().mode() & 0o777,
            0o755
        );
        let link = dir.path().join("Link.AppImage");
        std::os::unix::fs::symlink(&appimage, &link).unwrap();
        assert!(install::apply(Prepared::Package(link), None, &Relaunch::default()).is_err());
    }

    assert!(install::verify_windows_installer(&write("setup.exe", b"MZ\x90\x00")).is_ok());
    assert!(install::verify_windows_installer(&write("bad.exe", b"not-pe")).is_err());
    assert!(install::verify_windows_installer(&write("setup.msi", b"MZ\x90\x00")).is_err());
}
