use std::fs;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct StoredAccountBundle {
    pub owner_nsec: Option<String>,
    pub owner_pubkey_hex: String,
    pub device_nsec: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct StoredPendingDeviceLink {
    pub device_nsec: String,
    pub approval_bootstrap_json: String,
}

#[derive(Clone, Debug)]
pub enum SecretLoadResult<T> {
    Found(T),
    Missing,
    Unavailable(String),
}

pub trait SecretStore: Send + Sync {
    fn load(&self) -> Option<StoredAccountBundle>;
    fn load_result(&self) -> SecretLoadResult<StoredAccountBundle> {
        match self.load() {
            Some(bundle) => SecretLoadResult::Found(bundle),
            None => SecretLoadResult::Missing,
        }
    }
    fn save(&self, bundle: &StoredAccountBundle);
    fn save_result(&self, bundle: &StoredAccountBundle) -> Result<(), String> {
        self.save(bundle);
        Ok(())
    }
    fn load_pending_device_link(&self) -> Option<StoredPendingDeviceLink>;
    fn load_pending_device_link_result(&self) -> SecretLoadResult<StoredPendingDeviceLink> {
        match self.load_pending_device_link() {
            Some(link) => SecretLoadResult::Found(link),
            None => SecretLoadResult::Missing,
        }
    }
    fn save_pending_device_link(&self, link: &StoredPendingDeviceLink);
    fn save_pending_device_link_result(&self, link: &StoredPendingDeviceLink) -> Result<(), String> {
        self.save_pending_device_link(link);
        Ok(())
    }
    fn clear_pending_device_link(&self) -> bool;
    fn clear(&self) -> bool;
}

// File-backed store with mode 0600. Placeholder until libsecret/oo7 is wired.
pub struct FileSecretStore {
    path: PathBuf,
    pending_link_path: PathBuf,
}

impl FileSecretStore {
    pub fn new(secrets_dir: &Path) -> Self {
        let _ = ensure_secret_parent_dir(secrets_dir);
        Self {
            path: secrets_dir.join("account.json"),
            pending_link_path: secrets_dir.join("pending-device-link.json"),
        }
    }
}

impl SecretStore for FileSecretStore {
    fn load(&self) -> Option<StoredAccountBundle> {
        match self.load_result() {
            SecretLoadResult::Found(bundle) => Some(bundle),
            SecretLoadResult::Missing | SecretLoadResult::Unavailable(_) => None,
        }
    }

    fn load_result(&self) -> SecretLoadResult<StoredAccountBundle> {
        read_secret(&self.path)
    }

    fn save(&self, bundle: &StoredAccountBundle) {
        if let Err(error) = write_secret(&self.path, bundle) {
            eprintln!("Iris Chat file secret save failed: {error}");
        }
    }

    fn save_result(&self, bundle: &StoredAccountBundle) -> Result<(), String> {
        write_secret(&self.path, bundle)
    }

    fn load_pending_device_link(&self) -> Option<StoredPendingDeviceLink> {
        match self.load_pending_device_link_result() {
            SecretLoadResult::Found(link) => Some(link),
            SecretLoadResult::Missing | SecretLoadResult::Unavailable(_) => None,
        }
    }

    fn load_pending_device_link_result(&self) -> SecretLoadResult<StoredPendingDeviceLink> {
        read_secret(&self.pending_link_path)
    }

    fn save_pending_device_link(&self, link: &StoredPendingDeviceLink) {
        if let Err(error) = write_secret(&self.pending_link_path, link) {
            eprintln!("Iris Chat pending link secret save failed: {error}");
        }
    }

    fn save_pending_device_link_result(&self, link: &StoredPendingDeviceLink) -> Result<(), String> {
        write_secret(&self.pending_link_path, link)
    }

    fn clear_pending_device_link(&self) -> bool {
        remove_secret(&self.pending_link_path)
    }

    fn clear(&self) -> bool {
        let account_cleared = remove_secret(&self.path);
        let pending_cleared = self.clear_pending_device_link();
        account_cleared && pending_cleared
    }
}

fn read_secret<T: for<'de> Deserialize<'de>>(path: &Path) -> SecretLoadResult<T> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return SecretLoadResult::Missing;
        }
        Err(error) => {
            return SecretLoadResult::Unavailable(error.to_string());
        }
    };
    match serde_json::from_slice(&bytes) {
        Ok(value) => SecretLoadResult::Found(value),
        Err(_) => SecretLoadResult::Missing,
    }
}

fn ensure_secret_parent_dir(dir: &Path) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|error| error.to_string())?;
    let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    Ok(())
}

fn write_secret<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        ensure_secret_parent_dir(parent)?;
    }
    let json = serde_json::to_vec(value).map_err(|error| error.to_string())?;
    let (tmp, mut file) = create_secret_temp_file(path)?;
    let written = file.write_all(&json).and_then(|()| file.sync_all());
    drop(file);
    if let Err(error) = written {
        let _ = fs::remove_file(&tmp);
        return Err(error.to_string());
    }
    if let Err(error) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(error.to_string());
    }
    Ok(())
}

fn create_secret_temp_file(path: &Path) -> Result<(PathBuf, fs::File), String> {
    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| error.to_string())?
        .as_nanos();
    for _ in 0..8 {
        let sequence = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let tmp = path.with_extension(format!(
            "json.{}.{timestamp}.{sequence}.tmp",
            std::process::id()
        ));
        // Exclusive creation never follows a preexisting symlink and never
        // inherits the permissions of an old temporary file.
        match fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&tmp)
        {
            Ok(file) => return Ok((tmp, file)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.to_string()),
        }
    }
    Err("could not allocate temporary secret file".to_string())
}

fn remove_secret(path: &Path) -> bool {
    match fs::remove_file(path) {
        Ok(()) => !path.exists(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(error) => {
            eprintln!("Iris Chat file secret clear failed: {error}");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    fn temp_dir() -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("iris-chat-secret-store-{nanos}"))
    }

    #[test]
    fn file_secret_store_clear_removes_owner_and_device_bundle() {
        let dir = temp_dir();
        let store = FileSecretStore::new(&dir);
        store.save(&StoredAccountBundle {
            owner_nsec: Some("nsec1owner".to_string()),
            owner_pubkey_hex: "owner-hex".to_string(),
            device_nsec: "nsec1device".to_string(),
        });

        assert!(store.load().is_some());
        assert!(store.clear());
        assert!(store.load().is_none());

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn secret_save_does_not_follow_a_preexisting_temporary_symlink() {
        let dir = temp_dir();
        let store = FileSecretStore::new(&dir);
        let victim = dir.join("unrelated-file");
        fs::write(&victim, b"keep this file").unwrap();
        symlink(&victim, dir.join("account.json.tmp")).unwrap();

        store.save(&StoredAccountBundle {
            owner_nsec: Some("private owner key".into()),
            owner_pubkey_hex: "owner".into(),
            device_nsec: "private device key".into(),
        });

        assert_eq!(fs::read(&victim).unwrap(), b"keep this file");
        assert!(store.load().is_some());
        assert!(!fs::symlink_metadata(&store.path).unwrap().is_symlink());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn secret_save_does_not_reuse_a_world_readable_temporary_file() {
        let dir = temp_dir();
        let store = FileSecretStore::new(&dir);
        let stale = dir.join("pending-device-link.json.tmp");
        fs::write(&stale, b"unrelated data").unwrap();
        fs::set_permissions(&stale, fs::Permissions::from_mode(0o644)).unwrap();

        store.save_pending_device_link(&StoredPendingDeviceLink {
            device_nsec: "private device key".into(),
            approval_bootstrap_json: "private bootstrap".into(),
        });

        assert_eq!(fs::read(&stale).unwrap(), b"unrelated data");
        assert_eq!(
            fs::metadata(&store.pending_link_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert!(store.load_pending_device_link().is_some());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn secret_save_recreates_missing_parent_directory() {
        let dir = temp_dir();
        let store = FileSecretStore::new(&dir);
        fs::remove_dir_all(&dir).unwrap();
        assert!(!dir.exists());

        store
            .save_result(&StoredAccountBundle {
                owner_nsec: None,
                owner_pubkey_hex: "owner".into(),
                device_nsec: "device".into(),
            })
            .expect("save recreates missing parent directory");
        assert!(matches!(store.load_result(), SecretLoadResult::Found(_)));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn clear_attempts_both_account_and_pending_link_without_short_circuit() {
        let dir = temp_dir();
        let store = FileSecretStore::new(&dir);
        // Make account.json a non-empty directory so remove_file(&store.path) fails.
        fs::create_dir_all(store.path.join("nested")).unwrap();
        store
            .save_pending_device_link_result(&StoredPendingDeviceLink {
                device_nsec: "pending-device".into(),
                approval_bootstrap_json: "{}".into(),
            })
            .unwrap();
        assert!(store.load_pending_device_link().is_some());

        assert!(!store.clear());
        assert!(
            store.load_pending_device_link().is_none(),
            "pending link file must still be deleted even if account.json removal fails"
        );
        fs::remove_dir_all(dir).unwrap();
    }
}
