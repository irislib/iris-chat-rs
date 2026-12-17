use super::config::COMPILED_DEVICE_APPROVAL_RELAY_URL;
use super::persistence::apply_persisted_preferences;
use super::*;
mod actions;
mod suspend;

pub(super) const CATCH_UP_EVENT_PROCESS_CHUNK_SIZE: usize = 64;
const APP_RUNTIME_THREAD_STACK_BYTES: usize = 8 * 1024 * 1024;

impl AppCore {
    #[cfg(test)]
    pub fn new(
        update_tx: Sender<AppUpdate>,
        core_sender: Sender<CoreMsg>,
        data_dir: String,
        shared_state: Arc<RwLock<AppState>>,
    ) -> Self {
        Self::try_new(update_tx, core_sender, data_dir, shared_state).expect("start app core")
    }

    #[cfg(test)]
    pub fn try_new(
        update_tx: Sender<AppUpdate>,
        core_sender: Sender<CoreMsg>,
        data_dir: String,
        shared_state: Arc<RwLock<AppState>>,
    ) -> anyhow::Result<Self> {
        Self::try_new_with_priority_sender(
            update_tx,
            core_sender.clone(),
            core_sender,
            data_dir,
            shared_state,
        )
    }

    pub fn try_new_with_priority_sender(
        update_tx: Sender<AppUpdate>,
        core_sender: Sender<CoreMsg>,
        priority_sender: Sender<CoreMsg>,
        data_dir: String,
        shared_state: Arc<RwLock<AppState>>,
    ) -> anyhow::Result<Self> {
        let mut runtime_builder = tokio::runtime::Builder::new_multi_thread();
        // The default Tokio pool scales with CPU cores, adding scheduler
        // overhead, idle worker threads, and stack/allocator footprint even
        // while the app is idle. Mobile uses 2 async workers; desktop and CLI
        // cap at 4. Blocking jobs and FIPS packet encryption use separate pools.
        #[cfg(any(target_os = "android", target_os = "ios"))]
        let worker_threads = 2;
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        let worker_threads =
            std::thread::available_parallelism().map_or(2, |cores| cores.get().clamp(2, 4));
        runtime_builder.worker_threads(worker_threads);
        let runtime = runtime_builder
            .enable_all()
            .max_blocking_threads(8)
            // FIPS control-plane turns contain several deliberately bounded
            // async layers. Android's default Tokio worker stack overflows in
            // debug builds while polling a tree announce immediately after a
            // BLE Noise handshake, before the application receipt can run.
            .thread_stack_size(APP_RUNTIME_THREAD_STACK_BYTES)
            .build()?;

        let data_dir = PathBuf::from(data_dir);
        let data_dir_lock = DataDirLock::acquire(&data_dir)?;
        let active_core_lock = ActiveCoreLock::try_acquire(&data_dir).ok().flatten();
        let mut app_store = AppStore::new(open_database(&data_dir)?);
        let observed_external_write_version = app_store.external_write_version().unwrap_or(0);
        direct_files::interrupt_stored(&app_store.shared(), &data_dir);

        let mut state = AppState::empty();
        if let Some(persisted_preferences) = app_store.load_preferences_snapshot()? {
            apply_persisted_preferences(&mut state.preferences, &persisted_preferences);
        }
        match shared_state.write() {
            Ok(mut slot) => *slot = state.clone(),
            Err(poison) => *poison.into_inner() = state.clone(),
        }

        Ok(Self {
            update_tx,
            core_sender,
            priority_sender,
            shared_state,
            runtime,
            data_dir,
            attachment_service: None,
            state: state.clone(),
            logged_in: None,
            private_contacts: private_contacts::PrivateContactRuntime::default(),
            protocol_engine: None,
            startup_restore: Default::default(),
            deferred_startup_restore: None,
            pending_session_startup_follow_up: false,
            pending_linked_device: None,
            pending_signer_login: None,
            pending_remote_signer: None,
            pending_device_link_signer: None,
            device_approval_relay_urls: relay_urls_from_strings(&[
                COMPILED_DEVICE_APPROVAL_RELAY_URL.to_string(),
            ]),
            private_chat_invites: BTreeMap::new(),
            issued_invites: BTreeMap::new(),
            pending_invite_upload: None,
            open_invite_chat_on_join: true,
            pending_private_invite_responses: BTreeMap::new(),
            pending_private_invite_cleanup_retry: false,
            new_chat_notifications: BTreeMap::new(),
            pending_private_invite_lookup: None,
            pending_outgoing_invite_acceptance: None,
            threads: BTreeMap::new(),
            chat_deletions: BTreeMap::new(),
            chat_read_states: BTreeMap::new(),
            chat_mute_states: BTreeMap::new(),
            chat_pin_states: BTreeMap::new(),
            private_blocks: BTreeMap::new(),
            name_approvals: BTreeMap::new(),
            private_block_revision: 0,
            active_chat_id: None,
            screen_stack: Vec::new(),
            next_message_id: 1,
            owner_profiles: BTreeMap::new(),
            profile_directory: Default::default(),
            profile_metadata_fetch_inflight: HashSet::new(),
            app_keys: BTreeMap::new(),
            direct_chat_capability_runtime: DirectChatCapabilityRuntime::default(),
            pending_follow: None,
            social_graph: None,
            user_discovery: UserDiscoveryCache::default(),
            user_discovery_runtime: UserDiscoveryRuntime::default(),
            profile_search_runtime: ProfileSearchRuntime::default(),
            user_discovery_revision: 0,
            user_discovery_syncing: false,
            groups: BTreeMap::new(),
            group_pictures: BTreeMap::new(),
            typing_indicators: BTreeMap::new(),
            typing_floor_secs: BTreeMap::new(),
            chat_message_ttl_seconds: BTreeMap::new(),
            preferences: state.preferences.clone(),
            recent_handshake_peers: BTreeMap::new(),
            seen_event_ids: HashSet::new(),
            seen_event_order: VecDeque::new(),
            event_validation: Default::default(),
            timers: TimerTokens::default(),
            defer_owner_app_keys_publish: false,
            owner_registration_lookup_generation: None,
            current_device_labels: None,
            discovery_relays: Arc::default(),
            protocol_subscription_runtime: ProtocolSubscriptionRuntime::default(),
            relay_transport_runtime: RelayTransportRuntime::default(),
            relay_status: RelayStatusState::default(),
            relay_connected_count: 0,
            all_relays_offline_since_secs: None,
            device_sync: None,
            update_sources: UpdateSources::new(state.preferences.nostr_relay_urls.clone()),
            fips_traffic_history: Default::default(),
            calls: calls::CallRuntime::default(),
            pending_host_ble: None,
            host_ble_ownership: None,
            host_ble_attached: false,
            fips_nearby_links: Vec::new(),
            nearby_group_wakes_sent: Default::default(),
            group_member_add_notice_ids: BTreeMap::new(),
            recent_nearby_peers: BTreeMap::new(),
            native_lan_discovery_active: false,
            native_lan_peers: Arc::new(RwLock::new(BTreeMap::new())),
            last_emitted_lan_advert: None,
            fips_nearby_bootstrap: Default::default(),
            fips_connection_generation: 0,
            #[cfg(test)]
            test_fips_rendezvous_addr: None,
            #[cfg(test)]
            test_fips_udp: None,
            pending_relay_publishes: BTreeMap::new(),
            publication_task_cancellations: Default::default(),
            pending_relay_publish_inflight: HashSet::new(),
            pending_decrypted_delivery_acks: HashSet::new(),
            event_transport_channels: BTreeMap::new(),
            pending_mobile_push_events: VecDeque::new(),
            debug_log: VecDeque::new(),
            fips_nearby_receive_diagnostics: Default::default(),
            debug_event_counters: DebugEventCounters::default(),
            debug_snapshot: DebugSnapshotState::default(),
            batch: BatchState::default(),
            pending_outgoing_receipts: BTreeMap::new(),
            pending_delivered_receipts: BTreeMap::new(),
            pending_delivered_receipt_flush_due_at: None,
            pending_delivered_receipt_token: 0,
            request_decisions_cache: std::cell::RefCell::new(None),
            has_emitted_state: false,
            app_store,
            _data_dir_lock: data_dir_lock,
            active_core_lock,
            observed_external_write_version,
            cached_mobile_push: MobilePushSyncSnapshot::default(),
            // First rebuild populates the cache.
            mobile_push_dirty: true,
            suspended: false,
            ble_background: Default::default(),
            app_in_foreground: true,
            app_in_foreground_flag: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        })
    }

    /// Direct FFI reads share the core connection's mutex without queueing
    /// behind its foreground actions or relay batches.
    pub(crate) fn shared_db(&self) -> super::storage::SharedConnection {
        self.app_store.shared()
    }

    pub(crate) fn runtime_handle(&self) -> tokio::runtime::Handle {
        self.runtime.handle().clone()
    }

    pub fn handle_message(&mut self, msg: CoreMsg) -> bool {
        let t0 = crate::perflog::now_ms();
        let label: &'static str = match &msg {
            CoreMsg::Action(action) => match action {
                AppAction::OpenChat { .. } => "OpenChat",
                AppAction::SendMessage { .. } => "SendMessage",
                AppAction::PushScreen { .. } => "PushScreen",
                AppAction::NavigateBack => "NavigateBack",
                AppAction::UpdateScreenStack { .. } => "UpdateScreenStack",
                AppAction::AppForegrounded => "AppForegrounded",
                AppAction::MarkMessagesSeen { .. } => "MarkMessagesSeen",
                _ => "Action.other",
            },
            CoreMsg::Internal(event) => match event.as_ref() {
                InternalEvent::DeviceLinkSignerRepair { .. }
                | InternalEvent::DeviceLinkSignerRequest { .. }
                | InternalEvent::DeviceLinkSignerFinished { .. } => "DeviceLinkSigner",
                InternalEvent::RemoteSignerProgress { .. }
                | InternalEvent::RemoteSignerConnected { .. }
                | InternalEvent::RemoteSignerSigned { .. }
                | InternalEvent::RemoteSignerFailed { .. } => "RemoteSigner",
                InternalEvent::DirectFilesPrepared { .. } => "DirectFilesPrepared",
                InternalEvent::DirectFile { .. } => "DirectFile",
                InternalEvent::CallPacket { .. } => "CallPacket",
                InternalEvent::CallMediaBatch { .. } => "CallMediaBatch",
                InternalEvent::CallTick { .. } => "CallTick",
                InternalEvent::CallRecoveryTick { .. } => "CallRecoveryTick",
                InternalEvent::GroupCallTransportReady { .. }
                | InternalEvent::GroupCallPacket { .. }
                | InternalEvent::GroupCallDirectPeers { .. }
                | InternalEvent::GroupCallTick { .. } => "GroupCall",
                InternalEvent::SignerLoginFetched { .. } => "SignerLoginFetched",
                InternalEvent::SignerLoginPublished { .. } => "SignerLoginPublished",
                InternalEvent::SignerLoginTimedOut { .. } => "SignerLoginTimedOut",
                InternalEvent::RelayEvent(_) => "RelayEvent",
                InternalEvent::MeshEvent(_) => "MeshEvent",
                InternalEvent::FipsNearbyPacket { .. } => "FipsNearbyPacket",
                InternalEvent::FipsNearbyPeersChanged { .. } => "FipsNearbyPeersChanged",
                InternalEvent::ExpireNearbyPeers { .. } => "ExpireNearbyPeers",
                InternalEvent::FipsPeerDiscoveryNeeded { .. } => "FipsPeerDiscoveryNeeded",
                InternalEvent::FetchCatchUpEvents(_) => "FetchCatchUpEvents",
                InternalEvent::ProfileMetadataFetchFinished { .. } => {
                    "ProfileMetadataFetchFinished"
                }
                InternalEvent::DirectChatCapabilityFetchFinished { .. } => {
                    "DirectChatCapabilityFetchFinished"
                }
                InternalEvent::FollowUpdateReady { .. } => "FollowUpdateReady",
                InternalEvent::UserDiscoveryFetchFinished { .. } => "UserDiscoveryFetchFinished",
                InternalEvent::PrivateInviteResolved { .. } => "PrivateInviteResolved",
                InternalEvent::PrivateInviteUploaded { .. } => "PrivateInviteUploaded",
                InternalEvent::ProfileSearchRequested { .. } => "ProfileSearchRequested",
                InternalEvent::ProfileSearchDebounceElapsed { .. } => {
                    "ProfileSearchDebounceElapsed"
                }
                InternalEvent::ProfileSearchFetchFinished { .. } => "ProfileSearchFetchFinished",
                InternalEvent::ProfileSearchCapabilitiesReady { .. } => {
                    "ProfileSearchCapabilitiesReady"
                }
                InternalEvent::FetchTrackedPeerCatchUp { .. } => "FetchTrackedPeerCatchUp",
                InternalEvent::ProtocolSubscriptionLivenessCheck { .. } => {
                    "ProtocolSubscriptionLivenessCheck"
                }
                InternalEvent::RetryReadyProtocolWork { .. } => "RetryReadyProtocolWork",
                InternalEvent::PollPendingDeviceInvites { .. } => "PollPendingDeviceInvites",
                InternalEvent::PollPendingDeviceLink { .. } => "PollPendingDeviceLink",
                InternalEvent::PendingDeviceLinkRefreshFinished { .. } => {
                    "PendingDeviceLinkRefreshFinished"
                }
                InternalEvent::PruneExpiredMessages { .. } => "PruneExpiredMessages",
                InternalEvent::ExpireChatMutes { .. } => "ExpireChatMutes",
                InternalEvent::RelayStatusChanged { .. } => "RelayStatusChanged",
                InternalEvent::ProtocolSubscriptionReconcileCompleted { .. } => {
                    "ProtocolSubscriptionReconcileCompleted"
                }
                InternalEvent::RelayTransportConnectionFinished { .. } => {
                    "RelayTransportConnectionFinished"
                }
                #[cfg(not(target_os = "ios"))]
                InternalEvent::DebugSnapshotWriteFinished { .. } => "DebugSnapshotWriteFinished",
                InternalEvent::DebugLog { .. } => "DebugLog",
                InternalEvent::TypingIndicatorExpired { .. } => "TypingIndicatorExpired",
                InternalEvent::FlushPendingDeliveredReceipts { .. } => {
                    "FlushPendingDeliveredReceipts"
                }
                InternalEvent::RelayPublishDrainFinished { .. } => "RelayPublishDrainFinished",
                InternalEvent::RelayPublishDrainProgress { .. } => "RelayPublishDrainProgress",
                InternalEvent::SessionStartupFollowUp => "SessionStartupFollowUp",
                InternalEvent::PrivateContactSyncTick { .. } => "PrivateContactSyncTick",
                InternalEvent::RetryPendingRelayPublishes { .. } => "RetryPendingRelayPublishes",
                InternalEvent::AttachmentReceiptsUpdated => "AttachmentReceiptsUpdated",
                InternalEvent::AttachmentUploadFinished { .. } => "AttachmentUploadFinished",
                InternalEvent::AttachmentUploadProgress { .. } => "AttachmentUploadProgress",
                InternalEvent::ProfilePictureUploadFinished { .. } => {
                    "ProfilePictureUploadFinished"
                }
                InternalEvent::GroupPictureUploadFinished { .. } => "GroupPictureUploadFinished",
                InternalEvent::SyncComplete => "SyncComplete",
                InternalEvent::OwnerRegistrationLookupFinished { .. } => {
                    "OwnerRegistrationLookupFinished"
                }
                InternalEvent::ProtocolAuthorBackfillComplete { .. } => {
                    "ProtocolAuthorBackfillComplete"
                }
                InternalEvent::OpenChatFinalize { .. } => "OpenChatFinalize",
                InternalEvent::DeviceSyncPacket { .. } => "DeviceSyncPacket",
            },
            CoreMsg::ExportSupportBundle(_) => "ExportSupportBundle",
            CoreMsg::PeerProfileDebug { .. } => "PeerProfileDebug",
            CoreMsg::MutualGroups { .. } => "MutualGroups",
            CoreMsg::AcceptDirectFiles { .. } => "AcceptDirectFiles",
            CoreMsg::AttachHostBle { .. } => "AttachHostBle",
            CoreMsg::DetachHostBle { .. } => "DetachHostBle",
            CoreMsg::HostBleActivity { .. } => "HostBleActivity",
            CoreMsg::SetNativeLanDiscoveryActive { .. } => "SetNativeLanDiscoveryActive",
            CoreMsg::ReportNearbyLanPeer { .. } => "ReportNearbyLanPeer",
            CoreMsg::RemoveNearbyLanPeer { .. } => "RemoveNearbyLanPeer",
            CoreMsg::NearbyLanAdvertisement(_) => "NearbyLanAdvertisement",
            CoreMsg::NearbySnapshot(_) => "NearbySnapshot",
            CoreMsg::CorePerfCounters(_) => "CorePerfCounters",
            CoreMsg::PrepareForSuspend(_) => "PrepareForSuspend",
            CoreMsg::Shutdown(_) => "Shutdown",
            #[cfg(test)]
            CoreMsg::PanicForTest => "PanicForTest",
        };
        let _phase = match label {
            "OpenChat" => crate::perflog::phase("foreground.handle.OpenChat"),
            "SendMessage" => crate::perflog::phase("foreground.handle.SendMessage"),
            _ => None,
        };
        match msg {
            CoreMsg::Action(action) => self.handle_action(action),
            CoreMsg::AcceptDirectFiles {
                chat_id,
                transfer_id,
                destination,
            } => self.act_on_direct_files(
                &chat_id,
                &transfer_id,
                super::direct_files::Action::Accept(destination),
            ),
            CoreMsg::Internal(event) => self.handle_internal(*event),
            CoreMsg::ExportSupportBundle(reply_tx) => {
                self.export_support_bundle_with_traffic(reply_tx);
            }
            CoreMsg::PeerProfileDebug {
                owner_input,
                reply_tx,
            } => {
                self.fetch_missing_profile_metadata(&owner_input, "profile_debug");
                let _ = reply_tx.send(self.build_peer_profile_debug_snapshot(&owner_input));
            }
            CoreMsg::MutualGroups {
                owner_input,
                reply_tx,
            } => {
                let _ = reply_tx.send(self.mutual_groups_snapshot(&owner_input));
            }
            CoreMsg::AttachHostBle {
                attachment,
                reply_tx,
            } => {
                let ownership = attachment.ownership();
                let result = self.attach_host_ble(attachment);
                let accepted = result.is_ok();
                let delivered = reply_tx.send(result).is_ok();
                if accepted {
                    if !delivered || ownership.is_cancelled() {
                        self.detach_owned_host_ble(&ownership);
                    } else {
                        self.reconcile_device_sync();
                        // Cancellation may race the acknowledgement or bind.
                        // The scoped cleanup message also covers a later race.
                        if ownership.is_cancelled() {
                            self.detach_owned_host_ble(&ownership);
                        }
                    }
                }
            }
            CoreMsg::DetachHostBle {
                ownership,
                reply_tx,
            } => {
                self.detach_owned_host_ble(&ownership);
                let _ = reply_tx.send(());
            }
            CoreMsg::PrepareForSuspend(reply_tx) => {
                if !self.prepare_for_suspend() {
                    // Do not acknowledge a connection still holding a lock.
                    // Disconnect the reply and stop the worker; the FFI joins
                    // teardown before releasing its background allowance.
                    self.shutdown();
                    return false;
                }
                let _ = reply_tx.send(());
            }
            CoreMsg::HostBleActivity {
                ownership,
                generation,
                active,
                reply_tx,
            } => {
                let accepted = self.set_host_ble_activity(&ownership, generation, active);
                let _ = reply_tx.send(accepted);
            }
            CoreMsg::SetNativeLanDiscoveryActive { active } => {
                self.set_native_lan_discovery_active(active);
            }
            CoreMsg::ReportNearbyLanPeer { npub, addresses } => {
                self.report_nearby_lan_peer(&npub, addresses);
            }
            CoreMsg::RemoveNearbyLanPeer { npub } => {
                self.remove_nearby_lan_peer(&npub);
            }
            CoreMsg::NearbyLanAdvertisement(reply_tx) => {
                let _ = reply_tx.send(self.current_nearby_lan_advertisement());
            }
            CoreMsg::NearbySnapshot(reply_tx) => {
                let _ = reply_tx.send(self.build_nearby_snapshot().0);
            }
            CoreMsg::CorePerfCounters(reply_tx) => {
                let _ = reply_tx.send(crate::updates::CorePerfCountersSnapshot {
                    debug_snapshot_builds: self.debug_snapshot_build_count(),
                });
            }
            CoreMsg::Shutdown(reply_tx) => {
                self.shutdown();
                if let Some(reply_tx) = reply_tx {
                    let _ = reply_tx.send(());
                }
                return false;
            }
            #[cfg(test)]
            CoreMsg::PanicForTest => {
                panic!("test core panic");
            }
        }
        crate::perflog!(
            "handle_message label={label} elapsed_ms={}",
            crate::perflog::now_ms().saturating_sub(t0)
        );
        true
    }

    /// Process a coalesced batch of messages with a single rebuild + emit at
    /// the end. Returns false if any message asked the core to shut down.
    ///
    /// The FFI message pump uses this so a burst of relay events plus user
    /// actions (e.g. tapping a chat row while events are arriving) result in
    /// one UI update instead of one per message.
    pub fn handle_messages(&mut self, messages: Vec<CoreMsg>) -> bool {
        if messages.is_empty() {
            return true;
        }
        // Always batch so a single relay event that cascades into multiple
        // engine.persist() calls (sync_group_to_local_siblings → retry_pending_group_inputs
        // → retry_pending_group_fanouts → persist) issues one engine write at exit.
        self.enter_batch();
        let mut keep_running = true;
        for msg in messages {
            // Suspension is a storage barrier. Its acknowledgement lets iOS
            // release background time, so neither earlier batched writes nor
            // prepare_for_suspend's own persistence may wait for exit_batch.
            let suspending = matches!(
                &msg,
                CoreMsg::PrepareForSuspend(_) | CoreMsg::HostBleActivity { active: false, .. }
            );
            if suspending {
                self.exit_batch();
            }
            let handled = self.handle_message(msg);
            if suspending {
                self.enter_batch();
            }
            if !handled {
                keep_running = false;
                break;
            }
        }
        self.exit_batch();
        keep_running
    }

    pub(super) fn shutdown(&mut self) {
        self.stop_remote_signer();
        self.leave_group_call();
        self.finish_call("Call ended");
        self.push_debug_log("app.shutdown", "stopping core");
        self.pause_pending_linked_device();
        self.stop_device_sync();
        self.protocol_subscription_runtime = Default::default();
        self.reset_public_discovery();
        self.clear_update_sources();
        self.reset_pending_invite_acceptance();
        self.timers.device_invite_poll = self.timers.device_invite_poll.saturating_add(1);
        self.timers.protocol_reconnect = self.timers.protocol_reconnect.saturating_add(1);
        self.timers.protocol_liveness = self.timers.protocol_liveness.saturating_add(1);
        self.relay_status.watch_generation = self.relay_status.watch_generation.wrapping_add(1);
        self.relay_status.watch_urls.clear();
        self.relay_status.by_url.clear();
        self.debug_snapshot.write_generation = self.debug_snapshot.write_generation.wrapping_add(1);
        self.debug_snapshot.write_inflight = false;
        self.debug_snapshot.write_dirty = false;
        self.protocol_engine = None;
        self.active_core_lock = None;
        if let Some(existing) = self.logged_in.take() {
            self.runtime.block_on(async move {
                existing.client.unsubscribe_all().await;
                let _ = existing.client.shutdown().await;
                drop(existing);
            });
        }
    }

    pub(super) fn handle_internal(&mut self, event: InternalEvent) {
        match &event {
            InternalEvent::FipsNearbyPacket { .. } => self.release_nearby_rx_budget(),
            InternalEvent::GroupCallPacket { call_id, .. } => {
                self.release_group_call_rx_budget(call_id);
            }
            _ => {}
        }
        self.observe_fips_nearby_packet_arrival(&event);
        if self.suspended && !self.admit_background_ble_event(&event) {
            self.defer_background_ble_event(event);
            return;
        }
        match event {
            InternalEvent::DeviceLinkSignerRepair {
                token,
                heads,
                reply,
            } => {
                let result = self
                    .prepare_device_link_roster_repair(&token, &heads)
                    .map_err(|error| {
                        let reason = super::device_link_signer::safe_error(&error);
                        self.push_debug_log(
                            "device_link.approval",
                            format!("repair_failed: {reason}"),
                        );
                        reason.to_string()
                    });
                let _ = reply.send(result);
            }
            InternalEvent::DeviceLinkSignerRequest {
                token,
                unsigned_event_json,
                previous,
                reply,
            } => {
                let result = self
                    .sign_device_link_request(&token, &unsigned_event_json, previous.as_ref())
                    .map_err(|error| {
                        let reason = super::device_link_signer::safe_error(&error);
                        self.push_debug_log(
                            "device_link.approval",
                            format!("sign_request_failed: {reason}"),
                        );
                        reason.to_string()
                    });
                let _ = reply.send(result);
            }
            InternalEvent::DeviceLinkSignerFinished {
                token,
                success,
                error,
            } => self.finish_device_link_signer(&token, success, error),
            InternalEvent::PrivateContactSyncTick { generation } => {
                self.private_contact_sync_tick(generation);
            }
            event @ (InternalEvent::RemoteSignerProgress { .. }
            | InternalEvent::RemoteSignerConnected { .. }
            | InternalEvent::RemoteSignerSigned { .. }
            | InternalEvent::RemoteSignerFailed { .. }) => self.handle_remote_signer_event(event),
            InternalEvent::DirectFilesPrepared {
                generation,
                device,
                result,
            } => self.direct_files_prepared(generation, device, result),
            InternalEvent::DirectFile { generation, event } => {
                self.handle_direct_file_event(generation, event)
            }
            InternalEvent::CallPacket {
                source_pubkey_hex,
                source_port,
                data,
            } => self.handle_call_packet(&source_pubkey_hex, source_port, &data),
            InternalEvent::CallMediaBatch {
                packets,
                received_at,
                _permit,
            } => {
                // Do not turn a stalled core into a delayed video playback queue.
                if received_at.elapsed() <= Duration::from_millis(150) {
                    for (source, port, data) in packets {
                        self.handle_call_packet(&source, port, &data);
                    }
                }
            }
            InternalEvent::CallTick { call_id } => self.call_tick(&call_id),
            InternalEvent::CallRecoveryTick { call_id } => self.call_recovery_tick(&call_id),
            ev @ (InternalEvent::GroupCallTransportReady { .. }
            | InternalEvent::GroupCallPacket { .. }
            | InternalEvent::GroupCallDirectPeers { .. }
            | InternalEvent::GroupCallTick { .. }) => self.handle_group_call_internal(ev),
            InternalEvent::SignerLoginFetched { request_id, result } => {
                self.handle_signer_login_fetched(&request_id, result)
            }
            InternalEvent::SignerLoginPublished { request_id, result } => {
                self.handle_signer_login_published(&request_id, result)
            }
            InternalEvent::SignerLoginTimedOut { request_id } => {
                self.handle_signer_login_timeout(&request_id)
            }
            InternalEvent::RelayEvent(event) => {
                self.handle_relay_event_with_channel(event, "message servers");
            }
            InternalEvent::MeshEvent(event) => {
                self.handle_relay_event_with_channel(event, "FIPS mesh");
            }
            InternalEvent::FipsNearbyPacket {
                source_pubkey_hex,
                source_port,
                data,
            } => {
                self.handle_fips_nearby_packet(&source_pubkey_hex, source_port, &data);
            }
            InternalEvent::FipsNearbyPeersChanged { generation, peers } => {
                if generation == self.fips_connection_generation {
                    self.update_fips_connection_links(peers);
                    if let Some(device_sync) = &self.device_sync {
                        device_sync.advert_wake.notify_one();
                    }
                }
            }
            InternalEvent::ExpireNearbyPeers { generation } => {
                if generation == self.fips_connection_generation {
                    self.expire_recent_nearby_peers(Instant::now());
                }
            }
            event @ InternalEvent::FipsPeerDiscoveryNeeded { .. } => {
                self.handle_fips_peer_discovery_needed(event);
            }
            InternalEvent::FetchTrackedPeerCatchUp { token } => {
                if token
                    != self
                        .protocol_subscription_runtime
                        .tracked_peer_catch_up_token
                {
                    return;
                }
                self.protocol_subscription_runtime
                    .tracked_peer_catch_up_due_at = None;
                let should_fetch_tracked_peer_messages =
                    self.protocol_subscription_runtime.desired_plan
                        != self.protocol_subscription_runtime.applied_plan
                        || self.protocol_subscription_runtime.refresh_dirty
                        || self.peer_session_bootstrap_needed();
                self.push_debug_log(
                    "protocol.catch_up.schedule",
                    format!("fetch tracked peers messages={should_fetch_tracked_peer_messages}"),
                );
                self.fetch_recent_protocol_metadata_state();
                if should_fetch_tracked_peer_messages {
                    self.fetch_recent_messages_for_tracked_peers();
                }
                self.retry_protocol_engine_pending_work("tracked_peer_catch_up");
                if self.is_device_roster_open() {
                    self.fetch_pending_device_invites_for_local_owner();
                }
            }
            InternalEvent::ProtocolSubscriptionLivenessCheck { token } => {
                self.handle_protocol_subscription_liveness_check(token);
            }
            InternalEvent::RetryReadyProtocolWork { due_at } => {
                self.handle_ready_protocol_retry(due_at);
            }
            InternalEvent::PollPendingDeviceInvites { token } => {
                if token != self.timers.device_invite_poll
                    || !self.can_poll_pending_device_invites()
                {
                    return;
                }
                self.fetch_pending_device_invites_for_local_owner();
                self.schedule_pending_device_invite_poll(Duration::from_secs(
                    DEVICE_INVITE_DISCOVERY_POLL_SECS,
                ));
            }
            InternalEvent::PollPendingDeviceLink { token } => {
                if token != self.timers.pending_device_link_poll {
                    return;
                }
                self.refresh_pending_linked_device();
            }
            InternalEvent::PendingDeviceLinkRefreshFinished { token, mut events } => {
                if token != self.timers.pending_device_link_poll {
                    return;
                }
                if let Some(pending) = self.pending_linked_device.as_mut() {
                    pending.refresh_in_flight = false;
                }
                prioritize_app_keys_newest_first(&mut events);
                for event in events {
                    self.handle_relay_event_with_channel(event, "device approval server");
                    if self.pending_linked_device.is_none() {
                        return;
                    }
                }
                self.schedule_pending_linked_device_refresh(Duration::from_secs(
                    PENDING_DEVICE_LINK_RETRY_SECS,
                ));
            }
            InternalEvent::ExpireChatMutes { token } => self.handle_chat_mute_expiry(token),
            InternalEvent::PruneExpiredMessages { token } => {
                self.handle_prune_expired_messages(token);
            }
            InternalEvent::FetchCatchUpEvents(mut events) => {
                // Coalesce: a catch-up burst of N events used to cause N
                // rebuild_state + emit_state cycles, each pushing a fresh
                // FullState to the UI. On Android debug builds that meant
                // 16-19 recompositions in a row whenever the relay flushed
                // a backlog and the screen could be unresponsive for
                // seconds. Process bounded chunks inside batches so the UI
                // still gets coalesced updates without starving user actions.
                // Process newest AppKeys heads first across the whole batch so
                // an older historical roster in chunk 1 cannot falsely revoke
                // a device before the current roster in chunk 2 is seen.
                prioritize_app_keys_newest_first(&mut events);
                let remainder = if events.len() > CATCH_UP_EVENT_PROCESS_CHUNK_SIZE {
                    Some(events.split_off(CATCH_UP_EVENT_PROCESS_CHUNK_SIZE))
                } else {
                    None
                };
                self.enter_batch();
                for event in events {
                    self.handle_relay_event(event);
                }
                self.exit_batch();
                if let Some(remainder) = remainder {
                    let _ = self.core_sender.send(CoreMsg::Internal(Box::new(
                        InternalEvent::FetchCatchUpEvents(remainder),
                    )));
                }
            }
            InternalEvent::ProfileMetadataFetchFinished {
                owner_pubkey_hex,
                events,
                error,
            } => {
                self.profile_metadata_fetch_inflight
                    .remove(&owner_pubkey_hex);
                if let Some(error) = error {
                    self.push_debug_log(
                        "profile.metadata.fetch.error",
                        format!("owner={owner_pubkey_hex} error={error}"),
                    );
                    return;
                }
                self.push_debug_log(
                    "profile.metadata.fetch.result",
                    format!("owner={owner_pubkey_hex} events={}", events.len()),
                );
                if events.is_empty() {
                    return;
                }
                self.enter_batch();
                for event in events {
                    self.handle_relay_event(event);
                }
                self.exit_batch();
            }
            InternalEvent::DirectChatCapabilityFetchFinished {
                generation,
                token,
                owner_pubkey_hex,
                result,
            } => self.handle_direct_chat_capability_fetch_finished(
                generation,
                token,
                &owner_pubkey_hex,
                result,
            ),
            InternalEvent::FollowUpdateReady { request_id, result } => {
                self.finish_follow_update(&request_id, result)
            }
            InternalEvent::UserDiscoveryFetchFinished { token, result } => {
                self.handle_user_discovery_fetch_finished(token, result);
            }
            InternalEvent::PrivateInviteUploaded {
                request_id,
                owner,
                device,
                result,
            } => {
                self.finish_invite_upload(request_id, owner, device, result);
            }
            InternalEvent::PrivateInviteResolved {
                request_id,
                owner,
                result,
            } => {
                self.finish_private_invite_lookup(request_id, owner, result);
            }
            InternalEvent::ProfileSearchRequested { query } => {
                self.request_profile_search(&query);
            }
            InternalEvent::ProfileSearchDebounceElapsed { token, query } => {
                self.handle_profile_search_debounce_elapsed(token, &query);
            }
            InternalEvent::ProfileSearchFetchFinished {
                token,
                query,
                result,
            } => {
                self.handle_profile_search_fetch_finished(token, &query, result);
            }
            InternalEvent::ProfileSearchCapabilitiesReady {
                token,
                query,
                events,
            } => {
                self.handle_profile_search_capabilities_ready(token, &query, events);
            }
            InternalEvent::RelayStatusChanged {
                relay_url,
                status,
                generation,
            } => {
                self.handle_relay_status_changed_for_generation(relay_url, status, generation);
            }
            InternalEvent::ProtocolSubscriptionReconcileCompleted {
                generation,
                token,
                reason,
                plan,
                success,
                error,
                relay_statuses,
                connected_before,
                connected_after,
                filter_count,
            } => {
                self.handle_protocol_subscription_reconcile_completed(
                    generation,
                    token,
                    reason,
                    plan,
                    success,
                    error,
                    relay_statuses,
                    connected_before,
                    connected_after,
                    filter_count,
                );
            }
            InternalEvent::RelayTransportConnectionFinished {
                token,
                reason,
                relay_statuses,
                connected_count,
            } => {
                self.handle_relay_transport_connection_finished(
                    token,
                    reason,
                    relay_statuses,
                    connected_count,
                );
            }
            #[cfg(not(target_os = "ios"))]
            InternalEvent::DebugSnapshotWriteFinished { generation } => {
                self.handle_debug_snapshot_write_finished(generation);
            }
            InternalEvent::DebugLog { category, detail } => {
                if !self.handle_fips_nearby_diagnostic_debug_log(&category, &detail) {
                    self.push_debug_log(&category, detail);
                    self.persist_debug_snapshot_best_effort();
                }
            }
            InternalEvent::TypingIndicatorExpired { chat_id, author } => {
                let key = format!("{chat_id}\n{author}");
                let should_remove = self
                    .typing_indicators
                    .get(&key)
                    .map(|indicator| indicator.expires_at_secs <= unix_now().get())
                    .unwrap_or(false);
                if should_remove {
                    self.typing_indicators.remove(&key);
                    self.rebuild_state();
                    self.emit_state();
                }
            }
            InternalEvent::FlushPendingDeliveredReceipts { token } => {
                self.handle_pending_delivered_receipt_flush(token);
            }
            InternalEvent::RelayPublishDrainFinished { token, results } => {
                self.handle_relay_publish_drain_finished(token, results);
            }
            InternalEvent::RelayPublishDrainProgress { token, result } => {
                self.handle_relay_publish_drain_progress(token, result);
            }
            InternalEvent::SessionStartupFollowUp => {
                self.run_session_startup_follow_up();
            }
            InternalEvent::RetryPendingRelayPublishes { reason } => {
                self.retry_pending_relay_publishes(&reason);
            }
            InternalEvent::AttachmentReceiptsUpdated => {
                self.rebuild_state();
                self.emit_state();
            }
            InternalEvent::AttachmentUploadFinished {
                store_id,
                chat_id,
                result,
            } => {
                if self
                    .attachment_service
                    .as_ref()
                    .is_some_and(|s| s.store.id == store_id)
                {
                    self.handle_attachment_upload_finished(chat_id, result);
                }
            }
            InternalEvent::AttachmentUploadProgress {
                store_id,
                bytes_uploaded,
                total_bytes,
            } => {
                if store_id == 0
                    || self
                        .attachment_service
                        .as_ref()
                        .is_some_and(|s| s.store.id == store_id)
                {
                    self.handle_attachment_upload_progress(bytes_uploaded, total_bytes);
                }
            }
            InternalEvent::ProfilePictureUploadFinished { result } => {
                self.handle_profile_picture_upload_finished(result);
            }
            InternalEvent::GroupPictureUploadFinished { group_id, result } => {
                self.handle_group_picture_upload_finished(group_id, result);
            }
            InternalEvent::OwnerRegistrationLookupFinished {
                generation,
                owner,
                device,
                completed,
                queried,
                events,
            } => {
                self.complete_owner_registration_lookup(
                    generation, owner, device, completed, queried, events,
                );
            }
            InternalEvent::SyncComplete => {
                self.recover_deferred_owner_registration();
                self.protocol_subscription_runtime.protocol_fetch_in_flight = false;
                self.refresh_protocol_sync_busy();
                self.rebuild_state();
                self.emit_state();
            }
            InternalEvent::ProtocolAuthorBackfillComplete { reason } => {
                self.protocol_subscription_runtime
                    .protocol_author_backfill_in_flight = self
                    .protocol_subscription_runtime
                    .protocol_author_backfill_in_flight
                    .saturating_sub(1);
                self.push_debug_log(
                    "protocol.author_backfill.complete",
                    format!(
                        "reason={reason} remaining={}",
                        self.protocol_subscription_runtime
                            .protocol_author_backfill_in_flight
                    ),
                );
                self.refresh_protocol_sync_busy();
                self.rebuild_state();
                self.emit_state();
            }
            InternalEvent::OpenChatFinalize { chat_id } => {
                self.open_chat_finalize(&chat_id);
            }
            InternalEvent::DeviceSyncPacket {
                source_pubkey_hex,
                source_port,
                data,
            } => self.handle_device_sync_packet(&source_pubkey_hex, source_port, &data),
        }
    }
}

fn prioritize_app_keys_newest_first(events: &mut Vec<Event>) {
    if !events.iter().any(is_app_keys_event) {
        return;
    }
    let mut app_keys = Vec::new();
    let mut others = Vec::with_capacity(events.len());
    for event in events.drain(..) {
        if is_app_keys_event(&event) {
            app_keys.push(event);
        } else {
            others.push(event);
        }
    }
    app_keys.sort_by(|left, right| {
        right
            .created_at
            .cmp(&left.created_at)
            .then_with(|| left.id.cmp(&right.id))
    });
    events.extend(app_keys);
    events.extend(others);
}
