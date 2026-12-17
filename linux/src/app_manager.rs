#[path = "app_manager_helpers.rs"]
mod helpers;
use helpers::*;
#[path = "attachment_drafts.rs"]
mod attachment_drafts;
use attachment_drafts::AttachmentDrafts;
#[path = "app_manager/history.rs"]
mod history;
#[path = "app_manager/nearby.rs"]
mod nearby;
#[path = "app_manager/notifications.rs"]
mod notifications;
#[path = "app_manager/user_profiles.rs"]
mod user_profiles;
#[cfg(feature = "ui-tests")]
pub use history::verify_ui as verify_history_ui;
#[path = "app_manager/search.rs"]
mod search;
#[cfg(feature = "ui-tests")]
pub use search::verify_ui as verify_search_ui;

use std::cell::{Cell, RefCell};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use gtk::prelude::{ObjectExt, WidgetExt};
use iris_chat_core::{
    optimistic_push_screen_stack, pending_navigation_settled, AppAction, AppReconciler, AppState,
    AppUpdate, ChatThreadSnapshot, DesktopNearbyObserver, DesktopNearbySnapshot,
    DeviceAuthorizationState, FfiApp, FfiDesktopNearby, NearbyLanAdvertisement, OutgoingAttachment,
    Router, Screen, SearchResultSnapshot,
};
use serde::Serialize;

use crate::secure_storage::{
    FileSecretStore, SecretLoadResult, SecretStore, StoredAccountBundle, StoredPendingDeviceLink,
};

const ACTIVE_CHAT_SEEN_IDLE_LIMIT: Duration = Duration::from_secs(5 * 60);
const SECRET_CLEAR_FAILURE_TOAST: &str = "Could not clear secret key.";
const DISPATCH_FAILURE_TOAST: &str = "Action failed. Copy support bundle in Settings.";
const MAX_CLIENT_DEBUG_LOG_DETAIL_CHARS: usize = 1_000;
const MAX_CLIENT_DEBUG_LOG_ENTRIES: usize = 50;
const NAVIGATION_OVERRIDE_TTL: Duration = Duration::from_secs(10);
const RESTART_REQUIRED_TOAST: &str = "Iris needs restart. Copy support bundle in Settings.";
const ROUTE_CHAT_SNAPSHOT_LIMIT: u32 = 80;

struct PendingNavigationOverride {
    stack: Vec<Screen>,
    expires_at: Instant,
}

#[derive(Clone, Serialize)]
struct ClientDebugLogEntry {
    timestamp_secs: u64,
    category: String,
    detail: String,
}

/// Chat-list search box state. Lives on the UI thread; queries are
/// re-issued against the core whenever any field changes.
#[derive(Default, Clone, PartialEq, Eq)]
pub struct SearchUiState {
    pub query: String,
    pub people_expanded: bool,
    /// When set, restricts the messages section to a single chat — the
    /// "search in this chat" pill from Signal Desktop. We also stash
    /// the resolved display name so the chip can render without
    /// another lookup.
    pub scope_chat_id: Option<String>,
    pub scope_display_name: Option<String>,
    /// Bumped by chat-screen header taps so the chat list grabs focus
    /// on the search entry after navigating back.
    pub focus_request: u64,
}

pub struct AppManager {
    ffi: RefCell<Arc<FfiApp>>,
    core_generation: Arc<AtomicU64>,
    logout_in_flight: Arc<AtomicBool>,
    #[cfg(feature = "ui-tests")]
    profile_reader: RefCell<Option<user_profiles::ProfileReader>>,
    history_paging: RefCell<history::Paging>,
    update_rx: async_channel::Receiver<AppUpdate>,
    update_tx_ui: async_channel::Sender<AppUpdate>,
    secret_store: Arc<dyn SecretStore>,
    data_dir: PathBuf,
    updates: std::rc::Rc<crate::updater::DesktopUpdates>,
    nearby: RefCell<Arc<FfiDesktopNearby>>,
    nearby_tx: async_channel::Sender<DesktopNearbySnapshot>,
    #[cfg(all(target_os = "linux", not(target_env = "musl")))]
    native_lan: RefCell<Option<iris_chat_core::linux_lan::LinuxNearbyLan>>,
    #[cfg(all(target_os = "linux", not(target_env = "musl")))]
    native_ble: RefCell<Option<iris_chat_core::linux_ble::LinuxFipsBleRuntime>>,
    #[cfg(all(target_os = "linux", not(target_env = "musl")))]
    native_ble_failed: Cell<bool>,
    nearby_update_rx: async_channel::Receiver<DesktopNearbySnapshot>,
    nearby_snapshot: RefCell<DesktopNearbySnapshot>,
    nearby_bluetooth_peer_ids: RefCell<std::collections::HashSet<String>>,
    nearby_lan_peer_ids: RefCell<std::collections::HashSet<String>>,
    nearby_watchers: RefCell<Vec<Box<dyn Fn() -> bool>>>,
    nearby_avatar_badges: RefCell<Vec<(String, glib::WeakRef<gtk::Widget>)>>,
    user_profile_bindings: RefCell<Vec<crate::widgets::user_profile::Binding>>,
    local_state: RefCell<AppState>,
    last_rev_applied: Cell<u64>,
    bootstrap_in_flight: Cell<bool>,
    persisted_restore_in_flight: Cell<bool>,
    deferred_secret_store_restore: Cell<bool>,
    pending_navigation_override: RefCell<Option<PendingNavigationOverride>>,
    notification_routing: RefCell<crate::platform::notifications::NotificationRouting>,
    staged_attachments: std::rc::Rc<RefCell<AttachmentDrafts>>,
    search_ui: RefCell<SearchUiState>,
    search: RefCell<search::Search>,
    client_debug_log: RefCell<Vec<ClientDebugLogEntry>>,
    window_active: Cell<bool>,
    last_user_activity: RefCell<Instant>,
    last_synced_device_labels_key: RefCell<Option<String>>,
    automatic_revocation_logout_in_flight: Cell<bool>,
    device_removal_notice_pending: Cell<bool>,
}

struct Reconciler {
    tx: async_channel::Sender<AppUpdate>,
    secret_store: Arc<dyn SecretStore>,
    generation: u64,
    rev_offset: u64,
    core_generation: Arc<AtomicU64>,
    logout_in_flight: Arc<AtomicBool>,
}

struct NearbyObserver {
    tx: async_channel::Sender<DesktopNearbySnapshot>,
}

impl DesktopNearbyObserver for NearbyObserver {
    fn desktop_nearby_changed(&self, snapshot: DesktopNearbySnapshot) {
        let _ = self.tx.send_blocking(snapshot);
    }
}

impl AppReconciler for Reconciler {
    fn reconcile(&self, mut update: AppUpdate) {
        if self.core_generation.load(Ordering::SeqCst) != self.generation {
            return;
        }
        match &mut update {
            AppUpdate::PersistAccountBundle {
                owner_nsec,
                owner_pubkey_hex,
                device_nsec,
                ..
            } => {
                if self.logout_in_flight.load(Ordering::SeqCst) {
                    return;
                }
                let bundle = StoredAccountBundle {
                    owner_nsec: owner_nsec.clone(),
                    owner_pubkey_hex: owner_pubkey_hex.clone(),
                    device_nsec: device_nsec.clone(),
                };
                match self.secret_store.save_result(&bundle) {
                    Ok(()) => {
                        self.secret_store.clear_pending_device_link();
                    }
                    Err(error) => {
                        eprintln!("Iris Chat failed to persist account bundle: {error}");
                    }
                }
            }
            AppUpdate::PersistPendingDeviceLink {
                device_nsec,
                approval_bootstrap_json,
            } => {
                if self.logout_in_flight.load(Ordering::SeqCst) {
                    return;
                }
                if let Err(error) =
                    self.secret_store
                        .save_pending_device_link_result(&StoredPendingDeviceLink {
                            device_nsec: device_nsec.clone(),
                            approval_bootstrap_json: approval_bootstrap_json.clone(),
                        })
                {
                    eprintln!("Iris Chat failed to persist pending device link: {error}");
                }
            }
            AppUpdate::ClearPendingDeviceLink => {
                self.secret_store.clear_pending_device_link();
            }
            AppUpdate::FullState(state) => {
                if self.rev_offset > 0 {
                    state.rev = state.rev.saturating_add(self.rev_offset);
                }
            }
            _ => {}
        }
        let _ = self.tx.send_blocking(update);
    }
}

impl AppManager {
    pub(super) fn ffi(&self) -> Arc<FfiApp> {
        self.ffi.borrow().clone()
    }

    pub(super) fn nearby(&self) -> Arc<FfiDesktopNearby> {
        self.nearby.borrow().clone()
    }

    pub fn new() -> Self {
        let isolated_test_dir = std::env::var_os("IRIS_UI_TEST_RUN_ID")
            .filter(|value| !value.is_empty())
            .and_then(|_| std::env::var_os("IRIS_UI_TEST_DATA_DIR"))
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);
        let data_dir = ensure_dir(
            isolated_test_dir
                .clone()
                .unwrap_or_else(|| xdg_data_home().join("iris-chat")),
        );
        let secrets_dir =
            ensure_dir(isolated_test_dir.unwrap_or_else(|| xdg_config_home().join("iris-chat")));
        let secret_store: Arc<dyn SecretStore> = Arc::new(FileSecretStore::new(&secrets_dir));
        let core_generation = Arc::new(AtomicU64::new(0));
        let logout_in_flight = Arc::new(AtomicBool::new(false));

        let ffi = FfiApp::new(
            data_dir.to_string_lossy().to_string(),
            String::new(),
            env!("CARGO_PKG_VERSION").to_string(),
        );

        let (tx, rx) = async_channel::unbounded();
        let update_tx_ui = tx.clone();
        let (nearby_tx, nearby_rx) = async_channel::unbounded();
        let _ = catch_ffi("ffiapp.listen_for_updates", false, || {
            ffi.listen_for_updates(Box::new(Reconciler {
                tx,
                secret_store: secret_store.clone(),
                generation: 0,
                rev_offset: 0,
                core_generation: core_generation.clone(),
                logout_in_flight: logout_in_flight.clone(),
            }));
            true
        });
        let nearby = FfiDesktopNearby::new(
            ffi.clone(),
            Box::new(NearbyObserver {
                tx: nearby_tx.clone(),
            }),
        );
        #[cfg(all(target_os = "linux", not(target_env = "musl")))]
        let native_lan = if std::env::var_os("IRIS_UI_TEST_RUN_ID").is_none()
            || std::env::var_os("IRIS_ALLOW_TEST_LAN").is_some()
        {
            iris_chat_core::linux_lan::LinuxNearbyLan::start(ffi.clone())
        } else {
            None
        };
        let nearby_snapshot = catch_ffi("desktop_nearby.snapshot", empty_nearby_snapshot(), || {
            nearby.snapshot()
        });
        let initial_state = catch_ffi("ffiapp.state", app_state_restart_required(), || ffi.state());
        if crate::platform::startup::is_supported()
            && std::env::var_os("IRIS_UI_TEST_RUN_ID").is_none()
        {
            let _ = crate::platform::startup::set_enabled(
                initial_state.preferences.startup_at_login_enabled,
            );
        }

        let initial_device_revoked = current_device_revoked(&initial_state);
        let core_startup_failed = initial_state.account.is_none()
            && initial_state
                .toast
                .as_deref()
                .is_some_and(|toast| !toast.is_empty());

        let updates = crate::updater::DesktopUpdates::new(&data_dir);
        let manager = Self {
            ffi: RefCell::new(ffi),
            core_generation,
            logout_in_flight,
            #[cfg(feature = "ui-tests")]
            profile_reader: RefCell::new(None),
            history_paging: RefCell::new(history::Paging::default()),
            update_rx: rx,
            update_tx_ui,
            secret_store,
            data_dir: data_dir.clone(),
            updates,
            nearby: RefCell::new(nearby),
            nearby_tx,
            #[cfg(all(target_os = "linux", not(target_env = "musl")))]
            native_lan: RefCell::new(native_lan),
            #[cfg(all(target_os = "linux", not(target_env = "musl")))]
            native_ble: RefCell::new(None),
            #[cfg(all(target_os = "linux", not(target_env = "musl")))]
            native_ble_failed: Cell::new(false),
            nearby_update_rx: nearby_rx,
            nearby_snapshot: RefCell::new(nearby_snapshot),
            nearby_bluetooth_peer_ids: RefCell::new(std::collections::HashSet::new()),
            nearby_lan_peer_ids: RefCell::new(std::collections::HashSet::new()),
            nearby_watchers: RefCell::new(Vec::new()),
            nearby_avatar_badges: RefCell::new(Vec::new()),
            user_profile_bindings: RefCell::new(Vec::new()),
            last_rev_applied: Cell::new(initial_state.rev),
            local_state: RefCell::new(initial_state),
            bootstrap_in_flight: Cell::new(false),
            persisted_restore_in_flight: Cell::new(false),
            deferred_secret_store_restore: Cell::new(false),
            pending_navigation_override: RefCell::new(None),
            notification_routing: RefCell::new(
                crate::platform::notifications::NotificationRouting::new(&data_dir),
            ),
            staged_attachments: AttachmentDrafts::for_application(),
            search_ui: RefCell::new(SearchUiState::default()),
            search: RefCell::new(search::Search::default()),
            client_debug_log: RefCell::new(Vec::new()),
            window_active: Cell::new(false),
            last_user_activity: RefCell::new(Instant::now()),
            last_synced_device_labels_key: RefCell::new(None),
            automatic_revocation_logout_in_flight: Cell::new(false),
            device_removal_notice_pending: Cell::new(false),
        };
        if !initial_device_revoked && !core_startup_failed {
            manager.restore_persisted_session();
        }
        if !manager.logout_if_current_device_revoked(&manager.current_state()) {
            manager.sync_current_device_labels_if_needed(&manager.current_state());
            manager.sync_nearby_preference(&manager.current_state());
        }
        manager
    }

    fn restore_persisted_session(&self) {
        let pending_link_result = self.secret_store.load_pending_device_link_result();
        let bundle_result = self.secret_store.load_result();

        match pending_link_result {
            SecretLoadResult::Unavailable(error) => {
                eprintln!("Iris Chat pending link temporarily unavailable: {error}");
                self.deferred_secret_store_restore.set(true);
                self.persisted_restore_in_flight.set(false);
                self.bootstrap_in_flight.set(true);
                return;
            }
            SecretLoadResult::Found(link) => {
                if let SecretLoadResult::Found(existing_bundle) = &bundle_result {
                    if existing_bundle.device_nsec == link.device_nsec {
                        self.secret_store.clear_pending_device_link();
                    } else {
                        self.deferred_secret_store_restore.set(false);
                        let dispatched = self.catch_ffi_logged(
                            "ffiapp.restore_pending_device_link",
                            false,
                            || {
                                self.ffi().dispatch(AppAction::RestorePendingDeviceLink {
                                    device_nsec: link.device_nsec,
                                    approval_bootstrap_json: link.approval_bootstrap_json,
                                });
                                true
                            },
                        );
                        self.persisted_restore_in_flight.set(dispatched);
                        self.bootstrap_in_flight.set(dispatched);
                        return;
                    }
                } else {
                    self.deferred_secret_store_restore.set(false);
                    let dispatched = self.catch_ffi_logged(
                        "ffiapp.restore_pending_device_link",
                        false,
                        || {
                            self.ffi().dispatch(AppAction::RestorePendingDeviceLink {
                                device_nsec: link.device_nsec,
                                approval_bootstrap_json: link.approval_bootstrap_json,
                            });
                            true
                        },
                    );
                    self.persisted_restore_in_flight.set(dispatched);
                    self.bootstrap_in_flight.set(dispatched);
                    return;
                }
            }
            SecretLoadResult::Missing => {}
        }

        match bundle_result {
            SecretLoadResult::Unavailable(error) => {
                eprintln!("Iris Chat stored credentials temporarily unavailable: {error}");
                self.deferred_secret_store_restore.set(true);
                self.persisted_restore_in_flight.set(false);
                self.bootstrap_in_flight.set(true);
            }
            SecretLoadResult::Found(bundle) => {
                self.deferred_secret_store_restore.set(false);
                let dispatched =
                    self.catch_ffi_logged("ffiapp.restore_account_bundle", false, || {
                        self.ffi().dispatch(AppAction::RestoreAccountBundle {
                            owner_nsec: bundle.owner_nsec,
                            owner_pubkey_hex: bundle.owner_pubkey_hex,
                            device_nsec: bundle.device_nsec,
                        });
                        true
                    });
                self.persisted_restore_in_flight.set(dispatched);
                self.bootstrap_in_flight.set(dispatched);
            }
            SecretLoadResult::Missing => {
                self.deferred_secret_store_restore.set(false);
                self.persisted_restore_in_flight.set(false);
                self.bootstrap_in_flight.set(false);
            }
        }
    }

    pub fn shutdown(&self) {
        #[cfg(all(target_os = "linux", not(target_env = "musl")))]
        {
            if let Some(ble) = self.native_ble.borrow_mut().take() {
                ble.stop();
            }
            if let Some(lan) = self.native_lan.borrow_mut().take() {
                lan.stop();
            }
        }
        self.stop_nearby_safely(false);
        let _ = catch_ffi("ffiapp.shutdown_and_wait", (), || {
            self.ffi().shutdown_and_wait()
        });
    }

    pub fn updates(&self) -> std::rc::Rc<crate::updater::DesktopUpdates> {
        std::rc::Rc::clone(&self.updates)
    }

    pub fn search_ui(&self) -> SearchUiState {
        self.search_ui.borrow().clone()
    }

    pub fn set_search_query(&self, query: String) {
        let mut search = self.search_ui.borrow_mut();
        if search.query != query {
            search.people_expanded = false;
        }
        search.query = query;
    }

    pub fn expand_people_search(&self) {
        self.search_ui.borrow_mut().people_expanded = true;
    }

    pub fn enter_chat_scope(&self, chat_id: String, display_name: String) {
        let mut slot = self.search_ui.borrow_mut();
        slot.scope_chat_id = Some(chat_id);
        slot.scope_display_name = Some(display_name);
        slot.focus_request = slot.focus_request.wrapping_add(1);
        if slot.query.is_empty() {
            slot.query.clear();
        }
    }

    pub fn clear_chat_scope(&self) {
        let mut slot = self.search_ui.borrow_mut();
        slot.scope_chat_id = None;
        slot.scope_display_name = None;
    }

    pub fn clear_search(&self) {
        *self.search_ui.borrow_mut() = SearchUiState::default();
    }

    pub fn mutual_groups(&self, owner_input: &str) -> Vec<ChatThreadSnapshot> {
        self.catch_ffi_logged("ffiapp.mutual_groups", Vec::new(), || {
            self.ffi().mutual_groups(owner_input.to_string()).groups
        })
    }

    /// Re-emit the current `AppState` on the UI update channel so the
    /// window can rebuild the chat-list section after a search-bar
    /// edit. The channel already drives every other re-render, so we
    /// piggy-back on it instead of growing a parallel redraw path.
    pub fn redraw_ui(&self) {
        let state = self.current_state();
        let _ = self.update_tx_ui.send_blocking(AppUpdate::FullState(state));
    }

    pub fn staged_attachments(&self, chat_id: &str) -> Vec<OutgoingAttachment> {
        self.staged_attachments.borrow().get(chat_id)
    }

    pub fn attachment_draft_generation(&self) -> u64 {
        self.staged_attachments.borrow().generation()
    }

    pub fn stage_attachment(&self, chat_id: &str, attachment: OutgoingAttachment) {
        self.staged_attachments
            .borrow_mut()
            .stage(chat_id, attachment);
    }

    pub fn stage_clipboard_image(&self, chat_id: &str, file: tempfile::TempPath) {
        self.staged_attachments
            .borrow_mut()
            .stage_image(chat_id, file);
    }

    pub fn unstage_attachment(&self, chat_id: &str, file_path: &str) {
        self.staged_attachments
            .borrow_mut()
            .remove(chat_id, file_path);
    }

    pub fn take_staged_attachments(&self, chat_id: &str) -> Vec<OutgoingAttachment> {
        self.staged_attachments.borrow_mut().take(chat_id)
    }

    pub fn app_data_dir(&self) -> &std::path::Path {
        &self.data_dir
    }

    pub fn current_state(&self) -> AppState {
        self.local_state.borrow().clone()
    }

    pub fn contact_social_connection(
        &self,
        owner: &str,
    ) -> Option<iris_chat_core::SocialConnectionSnapshot> {
        self.local_state
            .borrow()
            .chat_list
            .iter()
            .find(|chat| {
                chat.kind == iris_chat_core::ChatKind::Direct
                    && chat.chat_id.eq_ignore_ascii_case(owner.trim())
            })
            .and_then(|chat| chat.social_connection.clone())
    }

    pub fn bootstrap_in_flight(&self) -> bool {
        self.bootstrap_in_flight.get()
    }

    pub fn update_rx(&self) -> async_channel::Receiver<AppUpdate> {
        self.update_rx.clone()
    }

    pub fn nearby_update_rx(&self) -> async_channel::Receiver<DesktopNearbySnapshot> {
        self.nearby_update_rx.clone()
    }

    pub fn nearby_snapshot(&self) -> DesktopNearbySnapshot {
        self.nearby_snapshot.borrow().clone()
    }

    pub fn apply_nearby_snapshot(&self, mut snapshot: DesktopNearbySnapshot) {
        // FIPS reports devices; Nearby shows people once.
        let mut owners = std::collections::HashSet::new();
        snapshot.peers.retain(|peer| {
            peer.owner_pubkey_hex
                .as_deref()
                .is_none_or(|owner| owners.insert(owner.to_ascii_lowercase()))
        });
        *self.nearby_snapshot.borrow_mut() = snapshot;
        self.refresh_nearby_avatar_badges(&self.current_state());
        self.notify_nearby_watchers();
    }

    pub fn apply_nearby_peers_update(
        &self,
        snapshot: DesktopNearbySnapshot,
        bluetooth_peer_ids: Vec<String>,
        lan_peer_ids: Vec<String>,
    ) {
        *self.nearby_bluetooth_peer_ids.borrow_mut() = bluetooth_peer_ids.into_iter().collect();
        *self.nearby_lan_peer_ids.borrow_mut() = lan_peer_ids.into_iter().collect();
        self.apply_nearby_snapshot(snapshot);
    }

    /// The desktop Nearby service reports visibility only; FIPS owns the peer
    /// list. Keep current peers while visible so start/stop cannot erase them.
    pub fn apply_nearby_service_snapshot(&self, snapshot: DesktopNearbySnapshot) {
        let prefs = self.current_state().preferences;
        let bluetooth_active = prefs.nearby_enabled && prefs.nearby_bluetooth_enabled;
        let visible = snapshot.visible || bluetooth_active;
        let peers = if visible {
            self.nearby_snapshot.borrow().peers.clone()
        } else {
            Vec::new()
        };
        let status = if !snapshot.visible && bluetooth_active {
            "Visible".to_string()
        } else {
            snapshot.status
        };
        self.apply_nearby_snapshot(DesktopNearbySnapshot {
            visible,
            status,
            peers,
        });
    }

    pub fn subscribe_nearby_changes(&self, watcher: impl Fn() -> bool + 'static) {
        self.nearby_watchers.borrow_mut().push(Box::new(watcher));
    }

    fn notify_nearby_watchers(&self) {
        let watchers = std::mem::take(&mut *self.nearby_watchers.borrow_mut());
        let remaining: Vec<_> = watchers.into_iter().filter(|watch| watch()).collect();
        let mut slot = self.nearby_watchers.borrow_mut();
        slot.splice(0..0, remaining);
    }

    pub fn update_nearby_lan_advertisement(&self, advertisement: Option<NearbyLanAdvertisement>) {
        #[cfg(all(target_os = "linux", not(target_env = "musl")))]
        if let Some(lan) = self.native_lan.borrow().as_ref() {
            lan.set_advertisement(advertisement);
        }
        #[cfg(not(all(target_os = "linux", not(target_env = "musl"))))]
        let _ = advertisement;
    }

    pub fn nearby_peer_is_bluetooth(&self, peer_id: &str) -> bool {
        self.nearby_bluetooth_peer_ids.borrow().contains(peer_id)
    }

    pub fn nearby_peer_is_lan(&self, peer_id: &str) -> bool {
        self.nearby_lan_peer_ids.borrow().contains(peer_id)
    }

    pub fn track_nearby_avatar_badge(&self, owner: &str, badge: &gtk::Widget) {
        let state = self.current_state();
        badge.set_visible(nearby_avatar_visible(
            &state,
            &self.nearby_snapshot.borrow(),
            owner,
        ));
        let mut badges = self.nearby_avatar_badges.borrow_mut();
        badges.retain(|(_, widget)| widget.upgrade().is_some());
        badges.push((owner.to_owned(), badge.downgrade()));
    }

    fn refresh_nearby_avatar_badges(&self, state: &AppState) {
        let nearby = self.nearby_snapshot.borrow();
        self.nearby_avatar_badges
            .borrow_mut()
            .retain(|(owner, badge)| {
                let Some(badge) = badge.upgrade() else {
                    return false;
                };
                badge.set_visible(nearby_avatar_visible(state, &nearby, owner));
                true
            });
    }

    pub fn accept_direct_files(
        &self,
        chat_id: String,
        transfer_id: String,
        destination: Arc<dyn iris_chat_core::DirectFileDestination>,
    ) {
        self.ffi()
            .accept_direct_files(chat_id, transfer_id, destination);
    }

    pub fn dispatch(&self, action: AppAction) {
        if self.handle_optimistic_navigation(action.clone()) {
            return;
        }
        self.dispatch_to_rust(action, false);
    }

    fn sync_current_device_labels_if_needed(&self, state: &AppState) {
        let current_device = state.device_roster.as_ref().and_then(|roster| {
            roster
                .devices
                .iter()
                .find(|device| device.is_current_device)
        });
        let device_label = current_device
            .and_then(|device| non_empty_owned(device.device_label.as_deref()))
            .filter(|name| {
                !matches!(
                    name.to_lowercase().as_str(),
                    "linked device" | "this device" | "unnamed device"
                )
            })
            .unwrap_or_else(local_device_label);
        let client_label = "Iris Chat Linux".to_string();
        let key = format!("{device_label}\x1F{client_label}");
        if self.last_synced_device_labels_key.borrow().as_deref() == Some(key.as_str()) {
            return;
        }
        *self.last_synced_device_labels_key.borrow_mut() = Some(key);
        self.dispatch_to_rust(
            AppAction::SetCurrentDeviceLabels {
                device_label,
                client_label,
            },
            false,
        );
    }

    pub fn receive_notification_chat(&self, payload: &str) {
        if self.automatic_revocation_logout_in_flight.get() {
            return;
        }
        let accepted = self.notification_routing.borrow_mut().receive(payload);
        if accepted {
            self.open_pending_notification_chat();
        }
    }

    pub fn notification_target(
        &self,
        chat_id: &str,
    ) -> Option<crate::platform::notifications::NotificationTarget> {
        let state = self.local_state.borrow();
        let account = state.account.as_ref()?;
        Some(
            self.notification_routing
                .borrow_mut()
                .target(&account.public_key_hex, chat_id),
        )
    }

    pub fn should_alert_for_call(&self, chat_id: &str) -> bool {
        let state = self.local_state.borrow();
        if !state.preferences.desktop_notifications_enabled {
            return false;
        }
        let chat_is_muted = state
            .chat_list
            .iter()
            .find(|chat| chat.chat_id == chat_id)
            .is_some_and(|chat| chat.is_muted);
        !chat_is_muted
    }

    fn open_pending_notification_chat(&self) {
        let state = self.current_state();
        if state.account.as_ref().is_some_and(|account| {
            account.authorization_state != DeviceAuthorizationState::Authorized
        }) {
            return;
        }
        let chat_id = self.notification_routing.borrow_mut().take(
            state
                .account
                .as_ref()
                .map(|account| account.public_key_hex.as_str()),
            &state.chat_list,
        );
        if let Some(chat_id) = chat_id {
            self.dispatch(AppAction::OpenChat { chat_id });
        }
    }

    pub fn apply_update(&self, update: AppUpdate) -> Option<AppUpdate> {
        match update {
            AppUpdate::FullState(state) => {
                // Ignore snapshots queued before logout until the core confirms
                // the account is gone; they must not restore calls or alerts.
                if self.automatic_revocation_logout_in_flight.get() && state.account.is_some() {
                    return None;
                }
                if state.rev <= self.last_rev_applied.get() {
                    let local = self.local_state.borrow();
                    if state.rev == local.rev && state.router == local.router {
                        return Some(AppUpdate::FullState(local.clone()));
                    }
                    return None;
                }
                let rev = state.rev;
                let mut reconciled = self.state_by_reconciling_pending_navigation(state);
                self.history_paging
                    .borrow_mut()
                    .reconcile(&self.local_state.borrow(), &mut reconciled);
                if reconciled.account.is_none() && self.device_removal_notice_pending.replace(false)
                {
                    reconciled.toast =
                        Some("This device was removed. You’ve been logged out.".into());
                }
                self.last_rev_applied.set(rev);
                *self.local_state.borrow_mut() = reconciled.clone();
                self.staged_attachments.borrow_mut().reconcile_busy(
                    reconciled.busy.uploading_attachment || reconciled.busy.sending_message,
                );
                self.user_profile_bindings
                    .borrow_mut()
                    .retain_mut(|binding| binding.refresh(self, &reconciled));
                if reconciled.account.is_none() {
                    self.automatic_revocation_logout_in_flight.set(false);
                }
                if self.logout_if_current_device_revoked(&reconciled) {
                    return Some(AppUpdate::FullState(reconciled));
                }
                self.settle_bootstrap_if_needed(&reconciled);
                self.sync_current_device_labels_if_needed(&reconciled);
                self.open_pending_notification_chat();
                Some(AppUpdate::FullState(self.current_state()))
            }
            other => Some(other),
        }
    }

    fn settle_bootstrap_if_needed(&self, state: &AppState) {
        if self.deferred_secret_store_restore.get() {
            self.bootstrap_in_flight.set(true);
            return;
        }
        if !self.persisted_restore_in_flight.get() {
            self.bootstrap_in_flight.set(false);
            return;
        }
        let restored_account = state.account.is_some();
        let finished_without_account = !state.busy.restoring_session
            && (state.link_device.is_some()
                || state
                    .toast
                    .as_deref()
                    .is_some_and(|toast| !toast.is_empty()));
        if !restored_account && !finished_without_account {
            self.bootstrap_in_flight.set(true);
            return;
        }
        self.persisted_restore_in_flight.set(false);
        self.bootstrap_in_flight.set(false);
    }

    fn handle_optimistic_navigation(&self, action: AppAction) -> bool {
        match action {
            AppAction::NavigateBack => {
                let stack = self.local_state.borrow().router.screen_stack.clone();
                if stack.is_empty() {
                    return true;
                }
                let next_stack = stack[..stack.len() - 1].to_vec();
                self.navigate_optimistically(
                    next_stack.clone(),
                    AppAction::UpdateScreenStack { stack: next_stack },
                );
                true
            }
            AppAction::OpenChat { chat_id } => {
                let trimmed = chat_id.trim().to_string();
                if !trimmed.is_empty() {
                    self.navigate_optimistically(
                        vec![Screen::Chat {
                            chat_id: trimmed.clone(),
                        }],
                        AppAction::OpenChat { chat_id: trimmed },
                    );
                }
                true
            }
            AppAction::PushScreen { screen } => {
                let predicted = {
                    let state = self.local_state.borrow();
                    optimistic_push_screen_stack(
                        state.account.is_some(),
                        state.router.screen_stack.clone(),
                        screen.clone(),
                    )
                };
                if let Some(stack) = predicted {
                    self.navigate_optimistically(stack, AppAction::PushScreen { screen });
                } else {
                    self.dispatch_to_rust(AppAction::PushScreen { screen }, false);
                }
                true
            }
            AppAction::UpdateScreenStack { stack } => {
                self.navigate_optimistically(stack.clone(), AppAction::UpdateScreenStack { stack });
                true
            }
            _ => false,
        }
    }

    fn navigate_optimistically(&self, stack: Vec<Screen>, action: AppAction) {
        *self.pending_navigation_override.borrow_mut() = Some(PendingNavigationOverride {
            stack: stack.clone(),
            expires_at: Instant::now() + NAVIGATION_OVERRIDE_TTL,
        });
        self.apply_local_screen_stack(stack);
        if !self.dispatch_to_rust(action, true) {
            *self.pending_navigation_override.borrow_mut() = None;
        }
    }

    fn state_by_reconciling_pending_navigation(&self, next_state: AppState) -> AppState {
        let mut pending_slot = self.pending_navigation_override.borrow_mut();
        let Some(pending) = pending_slot.as_ref() else {
            return next_state;
        };
        if pending_navigation_settled(
            next_state.account.is_some(),
            pending.stack.clone(),
            next_state.router.screen_stack.clone(),
            Instant::now() >= pending.expires_at,
        ) {
            *pending_slot = None;
            return next_state;
        }
        self.state_by_applying_local_screen_stack(pending.stack.clone(), next_state)
    }

    fn apply_local_screen_stack(&self, stack: Vec<Screen>) {
        let next_state =
            self.state_by_applying_local_screen_stack(stack, self.local_state.borrow().clone());
        self.history_paging.borrow_mut().update_scope(&next_state);
        *self.local_state.borrow_mut() = next_state.clone();
        let _ = self
            .update_tx_ui
            .send_blocking(AppUpdate::FullState(next_state));
    }

    fn state_by_applying_local_screen_stack(
        &self,
        stack: Vec<Screen>,
        mut base_state: AppState,
    ) -> AppState {
        let active = stack
            .last()
            .cloned()
            .unwrap_or_else(|| base_state.router.default_screen.clone());
        base_state.router = Router {
            default_screen: base_state.router.default_screen.clone(),
            screen_stack: stack,
        };
        match active {
            Screen::Chat { chat_id } => {
                if base_state
                    .current_chat
                    .as_ref()
                    .is_none_or(|chat| chat.chat_id != chat_id)
                {
                    base_state.current_chat =
                        self.catch_ffi_logged("ffiapp.chat_snapshot", None, || {
                            self.ffi().chat_snapshot(chat_id, ROUTE_CHAT_SNAPSHOT_LIMIT)
                        });
                }
                base_state.group_details = None;
            }
            Screen::DirectChatInfo { chat_id } => {
                if base_state
                    .current_chat
                    .as_ref()
                    .is_none_or(|chat| chat.chat_id != chat_id)
                {
                    base_state.current_chat =
                        self.catch_ffi_logged("ffiapp.chat_snapshot", None, || {
                            self.ffi().chat_snapshot(chat_id, ROUTE_CHAT_SNAPSHOT_LIMIT)
                        });
                }
                base_state.group_details = None;
            }
            Screen::GroupDetails { group_id } => {
                if base_state
                    .group_details
                    .as_ref()
                    .is_none_or(|details| details.group_id != group_id)
                {
                    base_state.group_details = None;
                }
            }
            _ => {
                base_state.current_chat = None;
                base_state.group_details = None;
            }
        }
        base_state
    }

    fn dispatch_to_rust(&self, action: AppAction, preserves_pending_navigation: bool) -> bool {
        if !preserves_pending_navigation && action_clears_pending_navigation(&action) {
            *self.pending_navigation_override.borrow_mut() = None;
        }
        let dispatched = self.catch_ffi_logged("ffiapp.dispatch", false, || {
            self.ffi().dispatch(action);
            true
        });
        if !dispatched {
            self.show_toast(DISPATCH_FAILURE_TOAST);
        }
        dispatched
    }

    pub fn set_window_active(&self, active: bool) {
        self.window_active.set(active);
        if active {
            self.record_user_activity();
            if self.deferred_secret_store_restore.get()
                && self.local_state.borrow().account.is_none()
            {
                self.restore_persisted_session();
            }
        }
    }

    pub fn window_active(&self) -> bool {
        self.window_active.get()
    }

    pub fn record_user_activity(&self) {
        *self.last_user_activity.borrow_mut() = Instant::now();
    }

    pub fn can_mark_active_chat_seen(&self) -> bool {
        self.window_active.get()
            && self.last_user_activity.borrow().elapsed() <= ACTIVE_CHAT_SEEN_IDLE_LIMIT
    }

    pub fn set_nearby_lan_enabled(&self, enabled: bool) {
        if enabled {
            if self.current_state().preferences.nearby_enabled {
                self.start_nearby_safely(true);
            }
        } else {
            self.stop_nearby_safely(true);
        }
        self.dispatch_to_rust(AppAction::SetNearbyLanEnabled { enabled }, false);
    }

    pub fn export_support_bundle_json(&self) -> String {
        let rust_json = self.catch_ffi_logged(
            "ffiapp.export_support_bundle_json",
            "{}".to_string(),
            || self.ffi().export_support_bundle_json(),
        );
        self.support_bundle_json_with_client_log(rust_json)
    }

    pub fn logout(&self) {
        self.history_paging.borrow_mut().clear();
        self.notification_routing.borrow_mut().clear_pending();
        self.automatic_revocation_logout_in_flight.set(true);
        self.logout_in_flight.store(true, Ordering::SeqCst);
        if !self.secret_store.clear() {
            self.logout_in_flight.store(false, Ordering::SeqCst);
            self.automatic_revocation_logout_in_flight.set(false);
            self.device_removal_notice_pending.set(false);
            self.show_toast(SECRET_CLEAR_FAILURE_TOAST);
            return;
        }
        let next_generation = self.core_generation.fetch_add(1, Ordering::SeqCst) + 1;
        self.clear_search();
        self.search.borrow_mut().reset_for_logout();
        #[cfg(all(target_os = "linux", not(target_env = "musl")))]
        {
            if let Some(ble) = self.native_ble.borrow_mut().take() {
                ble.stop();
            }
            if let Some(lan) = self.native_lan.borrow_mut().take() {
                lan.stop();
            }
            self.native_ble_failed.set(false);
        }
        self.stop_nearby_safely(false);
        self.nearby_bluetooth_peer_ids.borrow_mut().clear();
        self.nearby_lan_peer_ids.borrow_mut().clear();
        crate::widgets::image_cache::clear();
        let previous_ffi = self.ffi();
        let _ = self.catch_ffi_logged("ffiapp.logout", (), || {
            previous_ffi.dispatch(AppAction::Logout);
            previous_ffi.shutdown_and_wait();
        });
        let _ = std::fs::remove_dir_all(&self.data_dir);
        let _ = ensure_dir(self.data_dir.clone());
        self.notification_routing.borrow_mut().invalidate();
        self.staged_attachments.borrow_mut().clear();
        *self.last_synced_device_labels_key.borrow_mut() = None;
        self.deferred_secret_store_restore.set(false);
        self.persisted_restore_in_flight.set(false);
        self.bootstrap_in_flight.set(false);

        let rev_offset = self.last_rev_applied.get().saturating_add(1);
        let next_ffi = FfiApp::new(
            self.data_dir.to_string_lossy().to_string(),
            String::new(),
            env!("CARGO_PKG_VERSION").to_string(),
        );
        let _ = catch_ffi("ffiapp.listen_for_updates", false, || {
            next_ffi.listen_for_updates(Box::new(Reconciler {
                tx: self.update_tx_ui.clone(),
                secret_store: self.secret_store.clone(),
                generation: next_generation,
                rev_offset,
                core_generation: self.core_generation.clone(),
                logout_in_flight: self.logout_in_flight.clone(),
            }));
            true
        });
        let next_nearby = FfiDesktopNearby::new(
            next_ffi.clone(),
            Box::new(NearbyObserver {
                tx: self.nearby_tx.clone(),
            }),
        );
        #[cfg(all(target_os = "linux", not(target_env = "musl")))]
        let next_lan = if std::env::var_os("IRIS_UI_TEST_RUN_ID").is_none()
            || std::env::var_os("IRIS_ALLOW_TEST_LAN").is_some()
        {
            iris_chat_core::linux_lan::LinuxNearbyLan::start(next_ffi.clone())
        } else {
            None
        };
        *self.ffi.borrow_mut() = next_ffi.clone();
        *self.nearby.borrow_mut() = next_nearby;
        #[cfg(all(target_os = "linux", not(target_env = "musl")))]
        {
            *self.native_lan.borrow_mut() = next_lan;
        }
        self.logout_in_flight.store(false, Ordering::SeqCst);

        let mut logged_out_state =
            catch_ffi("ffiapp.state", app_state_restart_required(), || {
                next_ffi.state()
            });
        logged_out_state.rev = rev_offset;
        let _ = self
            .update_tx_ui
            .send_blocking(AppUpdate::FullState(logged_out_state));
    }

    fn logout_if_current_device_revoked(&self, state: &AppState) -> bool {
        if !current_device_revoked(state) || self.automatic_revocation_logout_in_flight.get() {
            return false;
        }
        self.device_removal_notice_pending.set(true);
        self.logout();
        true
    }

    pub(crate) fn show_toast(&self, text: &str) {
        let mut state = self.local_state.borrow().clone();
        state.toast = Some(text.to_string());
        *self.local_state.borrow_mut() = state.clone();
        let _ = self.update_tx_ui.send_blocking(AppUpdate::FullState(state));
    }

    fn catch_ffi_logged<T, F>(&self, label: &str, fallback: T, body: F) -> T
    where
        F: FnOnce() -> T,
    {
        match catch_unwind(AssertUnwindSafe(body)) {
            Ok(value) => value,
            Err(payload) => {
                let detail = panic_payload_message(payload.as_ref());
                self.log_client_failure(label, &detail);
                fallback
            }
        }
    }

    fn log_client_failure(&self, category: &str, detail: &str) {
        eprintln!("Iris Chat FFI call failed ({category}): {detail}");
        let mut log = self.client_debug_log.borrow_mut();
        log.push(ClientDebugLogEntry {
            timestamp_secs: iris_chat_core::perflog::now_ms() / 1_000,
            category: category.to_string(),
            detail: truncate_debug_detail(detail),
        });
        let excess = log.len().saturating_sub(MAX_CLIENT_DEBUG_LOG_ENTRIES);
        if excess > 0 {
            log.drain(0..excess);
        }
    }

    fn support_bundle_json_with_client_log(&self, rust_json: String) -> String {
        let client_log = self.client_debug_log.borrow().clone();
        if client_log.is_empty() {
            return rust_json;
        }
        let mut value = serde_json::from_str::<serde_json::Value>(&rust_json)
            .unwrap_or_else(|_| serde_json::json!({}));
        let Some(object) = value.as_object_mut() else {
            return rust_json;
        };
        if let Ok(log_value) = serde_json::to_value(client_log) {
            object.insert("client_log".to_string(), log_value);
        }
        serde_json::to_string_pretty(&value).unwrap_or(rust_json)
    }
}
