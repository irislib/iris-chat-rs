use super::*;

impl AppManager {
    pub fn set_nearby_bluetooth_enabled(&self, enabled: bool) {
        #[cfg(all(target_os = "linux", not(target_env = "musl")))]
        {
            self.native_ble_failed.set(false);
            if !enabled {
                if let Some(ble) = self.native_ble.borrow_mut().take() {
                    ble.stop();
                }
            }
        }
        self.dispatch_to_rust(AppAction::SetNearbyBluetoothEnabled { enabled }, false);
        self.notify_nearby_watchers();
    }

    pub fn set_nearby_enabled(&self, enabled: bool) {
        if !enabled {
            self.stop_nearby_safely(false);
            #[cfg(all(target_os = "linux", not(target_env = "musl")))]
            if let Some(ble) = self.native_ble.borrow_mut().take() {
                ble.stop();
            }
        } else {
            #[cfg(all(target_os = "linux", not(target_env = "musl")))]
            self.native_ble_failed.set(false);
        }
        self.dispatch_to_rust(AppAction::SetNearbyEnabled { enabled }, false);
        self.notify_nearby_watchers();
    }

    pub fn set_nearby_show_in_chat_list(&self, enabled: bool) {
        self.dispatch_to_rust(AppAction::SetNearbyShowInChatList { enabled }, false);
    }

    pub fn sync_nearby_preference(&self, state: &AppState) {
        self.refresh_nearby_avatar_badges(state);
        if state.preferences.nearby_enabled && state.preferences.nearby_lan_enabled {
            self.start_nearby_safely(false);
        } else if self.nearby_snapshot.borrow().visible
            && !(state.preferences.nearby_enabled && state.preferences.nearby_bluetooth_enabled)
        {
            self.stop_nearby_safely(false);
        }
        #[cfg(all(target_os = "linux", not(target_env = "musl")))]
        self.sync_native_bluetooth(state);
        self.notify_nearby_watchers();
    }

    #[cfg(all(target_os = "linux", not(target_env = "musl")))]
    fn sync_native_bluetooth(&self, state: &AppState) {
        let allow_ble = std::env::var_os("IRIS_UI_TEST_RUN_ID").is_none()
            || std::env::var_os("IRIS_ALLOW_TEST_BLE").is_some();
        let want_ble = allow_ble
            && state.account.is_some()
            && state.preferences.nearby_enabled
            && state.preferences.nearby_bluetooth_enabled;
        if want_ble {
            if self.native_ble.borrow().is_none() && !self.native_ble_failed.get() {
                match iris_chat_core::linux_ble::LinuxFipsBleRuntime::start(self.ffi.clone()) {
                    Ok(runtime) => {
                        *self.native_ble.borrow_mut() = Some(runtime);
                    }
                    Err(error) => {
                        self.native_ble_failed.set(true);
                        self.log_client_failure("linux_ble.start", &error);
                    }
                }
            }
        } else if let Some(ble) = self.native_ble.borrow_mut().take() {
            ble.stop();
        }
    }

    pub(super) fn start_nearby_safely(&self, show_toast_on_failure: bool) -> bool {
        let started = self.catch_ffi_logged("desktop_nearby.start", false, || {
            self.nearby.start(local_device_name());
            true
        });
        if !started && show_toast_on_failure {
            self.show_toast(DISPATCH_FAILURE_TOAST);
        }
        started
    }

    pub(super) fn stop_nearby_safely(&self, show_toast_on_failure: bool) -> bool {
        let stopped = self.catch_ffi_logged("desktop_nearby.stop", false, || {
            self.nearby.stop();
            true
        });
        if !stopped && show_toast_on_failure {
            self.show_toast(DISPATCH_FAILURE_TOAST);
        }
        stopped
    }
}
