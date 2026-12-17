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
        // Do not tear down the active session when startup restoration is paused
        // (for example during a background BLE wake after expiration cancelled
        // restore). Keep observed_external_write_version at its previous value so
        // the next foreground reloads cleanly.
        if self.startup_restore.is_paused() {
            self.push_debug_log(
                "storage.external_reload.deferred",
                format!("version={current} reason=startup_restore_paused"),
            );
            return false;
        }
        let previous = self.observed_external_write_version;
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
        self.observed_external_write_version = current;
        self.push_debug_log(
            "storage.external_reload",
            format!("previous_version={previous} current_version={current}"),
        );
        self.stop_attachment_service();
        if let Err(error) = self.start_session_inner(
            owner_pubkey,
            owner_keys.clone(),
            device_keys.clone(),
            true,
            true,
            false,
        ) {
            self.observed_external_write_version = previous;
            let deferred = error.is::<startup_restore::StartupRestoreDeferred>();
            self.push_debug_log("storage.external_reload.error", error.to_string());
            // `start_session_inner` cleared in-memory session state before failing.
            // Queue the exact bundle restore so the next foreground recovers instead
            // of stranding the user on the Welcome screen.
            self.deferred_startup_restore = Some(AppAction::RestoreAccountBundle {
                owner_nsec: owner_keys
                    .as_ref()
                    .map(|keys| keys.secret_key().to_secret_hex()),
                owner_pubkey_hex: owner_pubkey.to_hex(),
                device_nsec: device_keys.secret_key().to_secret_hex(),
            });
            self.state.busy.restoring_session = true;
            self.state.toast = if deferred {
                None
            } else {
                Some(error.to_string())
            };
            self.rebuild_state();
            self.emit_state();
            return true;
        }
        self.foreground_background_ble();
        true
    }
}
