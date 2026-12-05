use super::*;

#[test]
fn default_data_dir_uses_xdg_data_home_on_linux() {
    let path = default_data_dir_from_env(DefaultDataDirPlatform::Xdg, |key| match key {
        "XDG_DATA_HOME" => Some(OsString::from("/tmp/iris-xdg")),
        "HOME" => Some(OsString::from("/tmp/iris-home")),
        _ => None,
    });

    assert_eq!(path, PathBuf::from("/tmp/iris-xdg").join(CLI_APP_DIR_NAME));
}

#[test]
fn default_data_dir_falls_back_to_local_share_on_linux() {
    let path = default_data_dir_from_env(DefaultDataDirPlatform::Xdg, |key| match key {
        "HOME" => Some(OsString::from("/tmp/iris-home")),
        _ => None,
    });

    assert_eq!(
        path,
        PathBuf::from("/tmp/iris-home")
            .join(".local")
            .join("share")
            .join(CLI_APP_DIR_NAME)
    );
}

#[test]
fn default_data_dir_uses_application_support_on_macos() {
    let path = default_data_dir_from_env(DefaultDataDirPlatform::Macos, |key| match key {
        "HOME" => Some(OsString::from("/tmp/iris-home")),
        _ => None,
    });

    assert_eq!(
        path,
        PathBuf::from("/tmp/iris-home")
            .join("Library")
            .join("Application Support")
            .join(CLI_APP_DIR_NAME)
    );
}

#[test]
fn default_data_dir_uses_appdata_on_windows() {
    let path = default_data_dir_from_env(DefaultDataDirPlatform::Windows, |key| match key {
        "APPDATA" => Some(OsString::from(r"C:\Users\iris\AppData\Roaming")),
        "LOCALAPPDATA" => Some(OsString::from(r"C:\Users\iris\AppData\Local")),
        _ => None,
    });

    assert_eq!(
        path,
        PathBuf::from(r"C:\Users\iris\AppData\Roaming").join(CLI_APP_DIR_NAME)
    );
}

#[cfg(unix)]
#[test]
fn account_bundle_permissions_are_private_and_repaired() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir()?;
    let data_dir = temp.path().join(CLI_APP_DIR_NAME);
    let bundle = AccountBundle {
        owner_nsec: Some("nsec1owner".to_string()),
        owner_pubkey_hex: "owner-hex".to_string(),
        device_nsec: "nsec1device".to_string(),
    };

    write_account_bundle(&data_dir, &bundle)?;
    let account_path = account_bundle_path(&data_dir);

    assert_eq!(mode(&data_dir)?, 0o700);
    assert_eq!(mode(&account_path)?, 0o600);

    std::fs::set_permissions(&data_dir, std::fs::Permissions::from_mode(0o755))?;
    std::fs::set_permissions(&account_path, std::fs::Permissions::from_mode(0o644))?;

    assert!(read_account_bundle(&data_dir)?.is_some());
    assert_eq!(mode(&data_dir)?, 0o700);
    assert_eq!(mode(&account_path)?, 0o600);

    Ok(())
}

#[cfg(unix)]
fn mode(path: &Path) -> Result<u32> {
    use std::os::unix::fs::PermissionsExt;

    Ok(std::fs::metadata(path)?.permissions().mode() & 0o777)
}
