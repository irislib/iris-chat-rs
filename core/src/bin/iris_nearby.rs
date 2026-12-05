use std::path::Path;
use std::sync::Arc;
#[cfg(all(target_os = "linux", not(target_env = "musl")))]
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use anyhow::Result;
use clap::{Subcommand, ValueEnum};
use iris_chat_core::{
    AppAction, AppState, DesktopNearbySnapshot, FfiApp, NearbyLanAdvertisement,
};
use serde_json::{json, Value};

use super::{fail_on_toast, print_stream_envelope, CliApp};

#[derive(Subcommand)]
pub(super) enum NearbyCommands {
    /// Show nearby settings and currently visible nearby devices.
    Status,
    /// List currently visible nearby devices over Wi-Fi and Bluetooth.
    List,
    /// Stream nearby device presence updates until stopped.
    Watch {
        #[arg(long, default_value_t = 500)]
        interval_ms: u64,
        #[arg(long)]
        lan: bool,
        #[arg(long)]
        bluetooth: bool,
    },
    /// Enable nearby discovery.
    On,
    /// Disable nearby discovery.
    Off,
    /// Turn local Wi-Fi/LAN discovery on or off.
    Lan { mode: ToggleMode },
    /// Turn Bluetooth discovery on or off.
    Bluetooth { mode: ToggleMode },
    /// Turn nearby offline message forwarding (mailbag) on or off.
    Mailbag { mode: ToggleMode },
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub(super) enum ToggleMode {
    On,
    Off,
}

impl ToggleMode {
    fn enabled(self) -> bool {
        matches!(self, Self::On)
    }
}

#[derive(Clone, Debug)]
pub(super) struct CachedNearbyPeers {
    pub(super) revision: u64,
    pub(super) snapshot: DesktopNearbySnapshot,
    pub(super) bluetooth_peer_ids: Vec<String>,
    pub(super) lan_peer_ids: Vec<String>,
}

impl Default for CachedNearbyPeers {
    fn default() -> Self {
        Self {
            revision: 0,
            snapshot: DesktopNearbySnapshot {
                visible: false,
                status: "Off".to_string(),
                peers: Vec::new(),
            },
            bluetooth_peer_ids: Vec::new(),
            lan_peer_ids: Vec::new(),
        }
    }
}

pub(super) struct CliNativeNearby {
    app: Arc<FfiApp>,
    #[cfg(target_os = "macos")]
    macos_lan: Option<iris_chat_core::macos_lan::MacosNearbyLan>,
    #[cfg(all(target_os = "linux", not(target_env = "musl")))]
    linux_lan: Option<iris_chat_core::linux_lan::LinuxNearbyLan>,
    #[cfg(all(target_os = "linux", not(target_env = "musl")))]
    linux_ble: Mutex<Option<iris_chat_core::linux_ble::LinuxFipsBleRuntime>>,
}

impl CliNativeNearby {
    pub(super) fn start(app: Arc<FfiApp>) -> Self {
        #[cfg(target_os = "macos")]
        let macos_lan = iris_chat_core::macos_lan::MacosNearbyLan::start(app.clone());
        #[cfg(all(target_os = "linux", not(target_env = "musl")))]
        let linux_lan = iris_chat_core::linux_lan::LinuxNearbyLan::start(app.clone());
        Self {
            app,
            #[cfg(target_os = "macos")]
            macos_lan,
            #[cfg(all(target_os = "linux", not(target_env = "musl")))]
            linux_lan,
            #[cfg(all(target_os = "linux", not(target_env = "musl")))]
            linux_ble: Mutex::new(None),
        }
    }

    pub(super) fn set_lan_advertisement(&self, advertisement: Option<NearbyLanAdvertisement>) {
        #[cfg(target_os = "macos")]
        if let Some(lan) = &self.macos_lan {
            lan.set_advertisement(advertisement);
        }
        #[cfg(all(target_os = "linux", not(target_env = "musl")))]
        if let Some(lan) = &self.linux_lan {
            lan.set_advertisement(advertisement);
        }
        #[cfg(not(any(
            target_os = "macos",
            all(target_os = "linux", not(target_env = "musl"))
        )))]
        let _ = advertisement;
    }

    pub(super) fn sync_from_state(&self, state: &AppState) {
        self.set_lan_advertisement(self.app.nearby_lan_advertisement());
        let want_ble = state.account.is_some()
            && state.preferences.nearby_enabled
            && state.preferences.nearby_bluetooth_enabled;
        self.sync_bluetooth(want_ble);
    }

    #[cfg(all(target_os = "linux", not(target_env = "musl")))]
    fn sync_bluetooth(&self, want_ble: bool) {
        let Ok(mut slot) = self.linux_ble.lock() else {
            return;
        };
        if want_ble {
            if slot.is_none() {
                if let Ok(runtime) =
                    iris_chat_core::linux_ble::LinuxFipsBleRuntime::start(self.app.clone())
                {
                    *slot = Some(runtime);
                }
            }
        } else if let Some(runtime) = slot.take() {
            runtime.stop();
        }
    }

    #[cfg(not(all(target_os = "linux", not(target_env = "musl"))))]
    fn sync_bluetooth(&self, _want_ble: bool) {}
}

impl Drop for CliNativeNearby {
    fn drop(&mut self) {
        #[cfg(all(target_os = "linux", not(target_env = "musl")))]
        if let Ok(mut slot) = self.linux_ble.lock() {
            if let Some(runtime) = slot.take() {
                runtime.stop();
            }
        }
        #[cfg(target_os = "macos")]
        if let Some(lan) = self.macos_lan.take() {
            lan.stop();
        }
        #[cfg(all(target_os = "linux", not(target_env = "musl")))]
        if let Some(lan) = self.linux_lan.take() {
            lan.stop();
        }
    }
}

pub(super) fn nearby_peers_json(cached: &CachedNearbyPeers) -> Vec<Value> {
    cached
        .snapshot
        .peers
        .iter()
        .map(|peer| {
            let is_bt = cached.bluetooth_peer_ids.contains(&peer.id);
            let is_lan = cached.lan_peer_ids.contains(&peer.id);
            let mut transports = Vec::new();
            if is_bt {
                transports.push("bluetooth");
            }
            if is_lan {
                transports.push("lan");
            }
            let transport = match (is_bt, is_lan) {
                (true, true) => "bluetooth+lan",
                (true, false) => "bluetooth",
                (false, true) => "lan",
                (false, false) => "other",
            };
            json!({
                "id": peer.id,
                "name": peer.name,
                "owner_pubkey_hex": peer.owner_pubkey_hex,
                "transport": transport,
                "transports": transports,
                "last_seen_secs": peer.last_seen_secs,
            })
        })
        .collect()
}

pub(super) fn nearby_summary_json(state: &AppState, cached: &CachedNearbyPeers) -> Value {
    let peers = nearby_peers_json(cached);
    let visible = state.preferences.nearby_enabled
        && (state.preferences.nearby_lan_enabled || state.preferences.nearby_bluetooth_enabled);
    json!({
        "enabled": state.preferences.nearby_enabled,
        "visible": visible,
        "lan_enabled": state.preferences.nearby_lan_enabled,
        "bluetooth_enabled": state.preferences.nearby_bluetooth_enabled,
        "mailbag_enabled": state.preferences.nearby_mailbag_enabled,
        "peer_count": peers.len(),
        "peers": peers,
    })
}

pub(super) fn nearby_stream_payload(cached: &CachedNearbyPeers) -> Value {
    let peers = nearby_peers_json(cached);
    json!({
        "visible": cached.snapshot.visible,
        "peer_count": peers.len(),
        "peers": peers,
    })
}

pub(super) fn enable_requested_nearby_transports(
    cli: &CliApp,
    nearby_lan: bool,
    nearby_bluetooth: bool,
) -> Result<()> {
    if nearby_lan || nearby_bluetooth {
        cli.app
            .dispatch(AppAction::SetNearbyEnabled { enabled: true });
    }
    if nearby_lan {
        cli.app
            .dispatch(AppAction::SetNearbyLanEnabled { enabled: true });
    }
    if nearby_bluetooth {
        cli.app
            .dispatch(AppAction::SetNearbyBluetoothEnabled { enabled: true });
    }
    if nearby_lan || nearby_bluetooth {
        let state = cli.dispatch_and_wait(AppAction::AppForegrounded, Duration::from_secs(3))?;
        fail_on_toast(&state)?;
    }
    Ok(())
}

pub(super) fn handle_nearby_command(cli: &CliApp, command: NearbyCommands) -> Result<Value> {
    match command {
        NearbyCommands::Status | NearbyCommands::List => {
            let state = cli.app.state();
            let cached = cli.reconciler.nearby_snapshot(&cli.app);
            Ok(nearby_summary_json(&state, &cached))
        }
        NearbyCommands::On => {
            let state = cli.dispatch_and_wait(
                AppAction::SetNearbyEnabled { enabled: true },
                Duration::from_secs(3),
            )?;
            fail_on_toast(&state)?;
            let cached = cli.reconciler.nearby_snapshot(&cli.app);
            Ok(nearby_summary_json(&state, &cached))
        }
        NearbyCommands::Off => {
            let state = cli.dispatch_and_wait(
                AppAction::SetNearbyEnabled { enabled: false },
                Duration::from_secs(3),
            )?;
            fail_on_toast(&state)?;
            let cached = cli.reconciler.nearby_snapshot(&cli.app);
            Ok(nearby_summary_json(&state, &cached))
        }
        NearbyCommands::Lan { mode } => {
            if mode.enabled() {
                cli.app
                    .dispatch(AppAction::SetNearbyEnabled { enabled: true });
            }
            let state = cli.dispatch_and_wait(
                AppAction::SetNearbyLanEnabled {
                    enabled: mode.enabled(),
                },
                Duration::from_secs(3),
            )?;
            fail_on_toast(&state)?;
            let cached = cli.reconciler.nearby_snapshot(&cli.app);
            Ok(nearby_summary_json(&state, &cached))
        }
        NearbyCommands::Bluetooth { mode } => {
            if mode.enabled() {
                cli.app
                    .dispatch(AppAction::SetNearbyEnabled { enabled: true });
            }
            let state = cli.dispatch_and_wait(
                AppAction::SetNearbyBluetoothEnabled {
                    enabled: mode.enabled(),
                },
                Duration::from_secs(3),
            )?;
            fail_on_toast(&state)?;
            let cached = cli.reconciler.nearby_snapshot(&cli.app);
            Ok(nearby_summary_json(&state, &cached))
        }
        NearbyCommands::Mailbag { mode } => {
            let state = cli.dispatch_and_wait(
                AppAction::SetNearbyMailbagEnabled {
                    enabled: mode.enabled(),
                },
                Duration::from_secs(3),
            )?;
            fail_on_toast(&state)?;
            let cached = cli.reconciler.nearby_snapshot(&cli.app);
            Ok(nearby_summary_json(&state, &cached))
        }
        NearbyCommands::Watch { .. } => {
            anyhow::bail!("`nearby watch` must run directly or via `iris service`");
        }
    }
}

pub(super) fn watch_standalone(
    data_dir: &Path,
    interval_ms: u64,
    lan: bool,
    bluetooth: bool,
) -> Result<()> {
    let interval = Duration::from_millis(interval_ms.clamp(100, 10_000));
    let cli = CliApp::open(data_dir)?;
    let native = Arc::new(CliNativeNearby::start(cli.app.clone()));
    cli.reconciler.attach_native_nearby(native.clone());
    enable_requested_nearby_transports(&cli, lan, bluetooth)?;
    let state = cli.app.state();
    fail_on_toast(&state)?;
    native.sync_from_state(&state);
    let initial = cli.reconciler.nearby_snapshot(&cli.app);
    let mut last_rev = initial.revision;
    print_stream_envelope("nearby", nearby_stream_payload(&initial))?;
    loop {
        thread::sleep(interval);
        let current = cli.reconciler.nearby_snapshot(&cli.app);
        if current.revision != last_rev {
            last_rev = current.revision;
            print_stream_envelope("nearby", nearby_stream_payload(&current))?;
        }
    }
}
