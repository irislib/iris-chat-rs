use super::*;

impl AppCore {
    pub(super) fn acquire_active_core_lock_if_needed(&mut self) -> bool {
        if self.active_core_lock.is_some() {
            return true;
        }
        match ActiveCoreLock::try_acquire(&self.data_dir) {
            Ok(Some(lock)) => {
                self.active_core_lock = Some(lock);
                true
            }
            Ok(None) => false,
            Err(error) => {
                self.push_debug_log("storage.active_lock.error", error.to_string());
                false
            }
        }
    }

    pub(super) fn acquire_active_core_lock_with_wait(&mut self, timeout: Duration) -> bool {
        if self.active_core_lock.is_some() {
            return true;
        }
        match ActiveCoreLock::acquire_with_timeout(&self.data_dir, timeout, &|| false) {
            Ok(Some(lock)) => {
                self.active_core_lock = Some(lock);
                true
            }
            Ok(None) => false,
            Err(error) => {
                self.push_debug_log("storage.active_lock.error", error.to_string());
                false
            }
        }
    }

    pub(super) fn release_active_core_lock(&mut self) {
        self.active_core_lock = None;
    }

    pub(super) fn sync_observed_external_write_version(&mut self) {
        if let Ok(version) = self.app_store.external_write_version() {
            self.observed_external_write_version = version;
        }
    }

    /// Reloads in-memory session state when another process (for example the
    /// iOS Share Extension) committed messages or ratchet transitions to
    /// `core.sqlite3` while this process was suspended.
    ///
    /// Returns `true` if a full session reload was executed (which already
    /// schedules startup follow-up / reconnect / state emission).
    pub(super) fn reload_if_externally_modified(&mut self) -> bool {
        let current = match self.app_store.external_write_version() {
            Ok(version) => version,
            Err(error) => {
                self.push_debug_log("storage.external_version.error", error.to_string());
                return false;
            }
        };
        if current == self.observed_external_write_version {
            return false;
        }
        let previous = self.observed_external_write_version;
        self.observed_external_write_version = current;
        self.push_debug_log(
            "storage.external_reload",
            format!("previous_version={previous} current_version={current}"),
        );
        let Some((owner_pubkey, owner_keys, device_keys)) =
            self.logged_in.as_ref().map(|logged_in| {
                (
                    logged_in.owner_pubkey,
                    logged_in.owner_keys.clone(),
                    logged_in.device_keys.clone(),
                )
            })
        else {
            return false;
        };
        self.stop_attachment_service();
        if let Err(error) = self.start_session_inner(
            owner_pubkey,
            owner_keys,
            device_keys,
            true,
            true,
            false,
        ) {
            self.push_debug_log("storage.external_reload.error", error.to_string());
            return false;
        }
        self.foreground_background_ble();
        true
    }
}
