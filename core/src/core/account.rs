use super::account_app_keys::{
    known_app_keys_to_ndr, next_app_keys_created_at, next_removed_app_keys_created_at,
    normalize_device_label,
};
pub(super) use super::account_pending_link::connect_pending_device_link_client;
use super::account_pending_link::validate_link_authorization;
use super::persistence::apply_persisted_preferences;
use super::*;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};

impl AppCore {
    pub(super) fn create_account(&mut self, name: &str) {
        self.deferred_startup_restore = None;
        self.state.busy.creating_account = true;
        self.emit_state();

        let owner_keys = Keys::generate();
        let device_keys = Keys::generate();
        let owner_hex = owner_keys.public_key().to_hex();
        let trimmed_name = name.trim().to_string();

        if let Err(error) = self.start_primary_session(owner_keys, device_keys, false, false) {
            self.state.toast = Some(error.to_string());
        } else {
            let profile_name = if trimmed_name.is_empty() {
                super::profile::fallback_profile_name_for_identity(&owner_hex)
            } else {
                trimmed_name
            };
            self.set_local_profile_name(&profile_name);
            self.republish_local_identity_artifacts();
        }

        self.state.busy.creating_account = false;
        self.rebuild_state();
        self.emit_state();
    }

    pub(super) fn handle_app_foregrounded(&mut self) {
        // Authenticated call pushes also resume through here. Only the explicit
        // UI action changes visibility; a background wake keeps the UI hidden.
        // Lift the suspend gate even when not logged in so a re-foregrounded
        // unauthenticated app can process events again.
        self.suspended = false;
        self.acquire_active_core_lock_with_wait(Duration::from_secs(3));
        // The FFI grants a new epoch when foreground is enqueued. Do not clear
        // cancellation here: a newer allowance may already have expired while
        // this action waited behind the previous restore.
        if let Some(action) = self.deferred_startup_restore.take() {
            self.handle_action(action);
            return;
        }
        if self.reload_if_externally_modified() {
            return;
        }
        #[cfg(any(target_os = "ios", test))]
        if let Some(service) = &self.attachment_service {
            if let Err(error) = service.store.resume() {
                self.push_debug_log("attachment.resume.error", error.to_string());
            }
        }
        self.foreground_background_ble();
        self.expire_recent_nearby_peers(Instant::now());
        self.resume_remote_signer_events();
        self.expire_pending_signer_login();
        if self.pending_linked_device.is_some() {
            self.push_debug_log("session.link_resume", "refresh device approval");
            self.refresh_pending_linked_device();
            self.rebuild_state();
            self.emit_state();
            return;
        }
        if self.logged_in.is_none() {
            self.emit_state();
            return;
        }
        if std::mem::take(&mut self.pending_session_startup_follow_up) {
            self.push_debug_log(
                "app.foreground",
                "completing deferred startup follow-up after suspended reload",
            );
            self.refresh_private_discovery();
            self.refresh_private_mesh_discovery();
            self.reconcile_device_sync();
            self.refresh_device_sync_on_foreground();
            self.run_session_startup_follow_up();
            return;
        }

        let now = unix_now();
        self.preferences
            .timed_chat_mutes
            .retain(|mute| mute.until_secs > now.get());
        self.schedule_chat_mute_expiry();
        self.mark_mobile_push_dirty();
        let expired = self.prune_expired_messages(now.get());
        if expired > 0 {
            self.push_debug_log("messages.expired", format!("removed={expired}"));
        }
        self.drain_pending_mobile_push_events();
        self.push_debug_log("app.foreground", "refresh relay session");
        self.refresh_private_discovery();
        self.refresh_private_mesh_discovery();
        self.start_private_contact_sync();
        self.reconcile_device_sync();
        self.refresh_device_sync_on_foreground();
        self.schedule_session_connect();
        self.request_protocol_subscription_refresh_forced_reconnect_if_offline();
        let _fetching_recent_protocol_state = self.fetch_recent_protocol_state();
        self.refresh_foreground_chats();
        self.retry_protocol_engine_pending_work("app_foreground");
        self.retry_pending_relay_publishes("app_foreground");
        self.prune_pending_private_invite_responses();
        self.refresh_protocol_sync_busy();
        self.rebuild_persist_and_emit_state();
    }

    pub(super) fn set_current_device_labels(&mut self, device_label: &str, client_label: &str) {
        let labels = CurrentDeviceLabels {
            device_label: normalize_device_label(device_label),
            client_label: normalize_device_label(client_label),
        };
        if labels.device_label.is_none() && labels.client_label.is_none() {
            return;
        }
        self.current_device_labels = Some(labels);

        let changed =
            self.apply_current_device_labels_to_local_app_keys(!self.defer_owner_app_keys_publish);
        if changed && !self.defer_owner_app_keys_publish {
            self.publish_local_app_keys();
        }
        if changed {
            self.persist_best_effort();
            self.broadcast_private_device_labels();
            self.broadcast_device_sync_snapshot();
        }
        self.rebuild_persist_and_emit_state();
    }

    pub(super) fn restore_primary_session(&mut self, owner_nsec: &str) {
        self.deferred_startup_restore = None;
        self.state.busy.restoring_session = true;
        self.emit_state();

        match Keys::parse(owner_nsec.trim()) {
            Ok(owner_keys) => {
                let owner_pubkey_hex = owner_keys.public_key().to_hex();
                if let Err(error) =
                    self.start_primary_session(owner_keys, Keys::generate(), true, false)
                {
                    if error.is::<startup_restore::StartupRestoreDeferred>() {
                        self.deferred_startup_restore = Some(AppAction::RestoreSession {
                            owner_nsec: owner_nsec.to_owned(),
                        });
                        self.state.toast = None;
                        self.rebuild_state();
                        self.emit_state();
                        return;
                    }
                    self.state.toast = Some(error.to_string());
                } else {
                    self.fetch_missing_profile_metadata(&owner_pubkey_hex, "session_restore");
                }
            }
            Err(_) => {
                self.state.toast = Some("Invalid key.".to_string());
            }
        }

        self.state.busy.restoring_session = false;
        self.rebuild_state();
        self.emit_state();
    }

    pub(super) fn restore_account_bundle(
        &mut self,
        owner_nsec: Option<String>,
        owner_pubkey_hex: &str,
        device_nsec: &str,
    ) {
        self.deferred_startup_restore = None;
        let restore_action = AppAction::RestoreAccountBundle {
            owner_nsec: owner_nsec.clone(),
            owner_pubkey_hex: owner_pubkey_hex.to_owned(),
            device_nsec: device_nsec.to_owned(),
        };
        self.push_debug_log(
            "session.restore_bundle",
            format!(
                "owner_pubkey_hex={} has_owner_nsec={}",
                owner_pubkey_hex.trim(),
                owner_nsec
                    .as_ref()
                    .map(|value| !value.trim().is_empty())
                    .unwrap_or(false),
            ),
        );
        self.state.busy.restoring_session = true;
        self.emit_state();

        let result = (|| -> anyhow::Result<()> {
            let owner_pubkey = parse_owner_input(owner_pubkey_hex)?;
            let owner_keys = match owner_nsec {
                Some(secret) => {
                    let keys =
                        Keys::parse(secret.trim()).map_err(|_| anyhow::anyhow!("Invalid key."))?;
                    if keys.public_key() != owner_pubkey {
                        return Err(anyhow::anyhow!(
                            "stored owner secret does not match stored owner pubkey"
                        ));
                    }
                    Some(keys)
                }
                None => None,
            };
            let device_keys = Keys::parse(device_nsec.trim())
                .map_err(|error| anyhow::anyhow!(error.to_string()))?;
            let allow_protocol_restore = self.restored_bundle_has_current_owner_app_keys(
                owner_pubkey,
                device_keys.public_key(),
                owner_keys.is_some(),
            );
            self.start_session(
                owner_pubkey,
                owner_keys,
                device_keys,
                true,
                allow_protocol_restore,
            )?;
            self.fetch_missing_profile_metadata(&owner_pubkey.to_hex(), "session_restore");
            Ok(())
        })();

        if let Err(error) = result {
            if error.is::<startup_restore::StartupRestoreDeferred>() {
                self.deferred_startup_restore = Some(restore_action);
                self.state.toast = None;
                self.state.busy.restoring_session = true;
                self.rebuild_state();
                self.emit_state();
                return;
            }
            self.state.toast = Some(error.to_string());
        }

        self.state.busy.restoring_session = false;
        self.rebuild_state();
        self.emit_state();
    }

    fn restored_bundle_has_current_owner_app_keys(
        &mut self,
        owner_pubkey: PublicKey,
        device_pubkey: PublicKey,
        has_owner_keys: bool,
    ) -> bool {
        if !has_owner_keys {
            return true;
        }

        let owner_hex = owner_pubkey.to_hex();
        let device_hex = device_pubkey.to_hex();
        match self.app_store.has_app_key_device(&owner_hex, &device_hex) {
            Ok(found) => found,
            Err(error) => {
                self.push_debug_log(
                    "session.restore_bundle",
                    format!("ignored_app_keys_probe_error={error}"),
                );
                false
            }
        }
    }

    pub(super) fn install_pending_linked_device(
        &mut self,
        device_keys: Keys,
        approval_bootstrap: NostrIdentityDeviceApprovalBootstrap,
        pairing_invite: Invite,
        pairing_url: String,
        persist: bool,
    ) {
        self.stop_remote_signer();
        self.pending_signer_login = None;
        let pairing_client = Client::new(device_keys.clone());
        self.start_notifications_loop(pairing_client.clone());
        if persist {
            let secret = |keys: &Keys| {
                keys.secret_key()
                    .to_bech32()
                    .unwrap_or_else(|_| keys.secret_key().to_secret_hex())
            };
            if let Ok(approval_bootstrap_json) = serde_json::to_string(&approval_bootstrap) {
                let _ = self.update_tx.send(AppUpdate::PersistPendingDeviceLink {
                    device_nsec: secret(&device_keys),
                    approval_bootstrap_json,
                });
            }
        }
        self.pending_linked_device = Some(PendingLinkedDeviceState {
            device_keys,
            pairing_client,
            pairing_invite,
            pairing_url,
            authorized_app_keys_event: None,
            pending_response: None,
            refresh_in_flight: false,
        });
        self.refresh_pending_linked_device();
    }

    fn pending_linked_device_filters(pending: &PendingLinkedDeviceState) -> Vec<Filter> {
        let invite_pubkeys: Vec<_> = pending
            .pairing_invite
            .inviter_ephemeral_public_key
            .to_nostr()
            .into_iter()
            .collect();
        vec![
            Filter::new()
                .kind(Kind::from(INVITE_RESPONSE_KIND as u16))
                .pubkeys(invite_pubkeys),
            build_app_keys_device_authorization_filter(pending.device_keys.public_key()),
        ]
    }

    pub(super) fn refresh_pending_linked_device(&mut self) {
        let Some(pending) = self
            .pending_linked_device
            .as_mut()
            .filter(|pending| !pending.refresh_in_flight)
        else {
            return;
        };
        if self.suspended {
            return;
        }
        pending.refresh_in_flight = true;
        self.timers.pending_device_link_poll = self.timers.pending_device_link_poll.wrapping_add(1);
        let token = self.timers.pending_device_link_poll;
        let client = pending.pairing_client.clone();
        let filters = Self::pending_linked_device_filters(pending);
        let relay_urls = self.device_approval_relay_urls.clone();
        let tx = self.core_sender.clone();
        let discovery = self.discovery_relays.clone();
        let scope = self.cold_read_scope();
        self.runtime.spawn(async move {
            connect_pending_device_link_client(&client, &relay_urls).await;
            for (id, filter) in ["link-device-response", "link-device-approval"]
                .into_iter()
                .zip(filters.iter().cloned())
            {
                let _ = client
                    .subscribe_with_id(SubscriptionId::new(id), filter, None)
                    .await;
            }
            let events = super::protocol::fetch_events_for_filters(
                &client,
                &discovery,
                &scope,
                filters,
                Duration::from_secs(PENDING_DEVICE_LINK_FETCH_TIMEOUT_SECS),
            )
            .await
            .unwrap_or_default();
            let _ = tx.send(CoreMsg::Internal(Box::new(
                InternalEvent::PendingDeviceLinkRefreshFinished { token, events },
            )));
        });
    }

    pub(super) fn schedule_pending_linked_device_refresh(&mut self, after: Duration) {
        if self.pending_linked_device.is_none() || self.suspended {
            return;
        }
        self.timers.pending_device_link_poll = self.timers.pending_device_link_poll.wrapping_add(1);
        let token = self.timers.pending_device_link_poll;
        let tx = self.core_sender.clone();
        self.runtime.spawn(async move {
            sleep(after).await;
            let _ = tx.send(CoreMsg::Internal(Box::new(
                InternalEvent::PollPendingDeviceLink { token },
            )));
        });
    }

    pub(super) fn pause_pending_linked_device(&mut self) {
        self.timers.pending_device_link_poll = self.timers.pending_device_link_poll.wrapping_add(1);
        let Some(pending) = self.pending_linked_device.as_mut() else {
            return;
        };
        pending.refresh_in_flight = false;
        let client = pending.pairing_client.clone();
        self.runtime.block_on(async move {
            let _ = tokio::time::timeout(Duration::from_millis(750), async move {
                client.unsubscribe_all().await;
                client.disconnect().await;
            })
            .await;
        });
    }

    pub(super) fn stop_pending_linked_device(&mut self) {
        self.stop_pending_linked_device_inner(true);
    }

    fn stop_pending_linked_device_inner(&mut self, clear_persisted: bool) {
        self.timers.pending_device_link_poll = self.timers.pending_device_link_poll.wrapping_add(1);
        let Some(pending) = self.pending_linked_device.take() else {
            return;
        };
        if clear_persisted {
            let _ = self.update_tx.send(AppUpdate::ClearPendingDeviceLink);
        }
        let client = pending.pairing_client;
        self.runtime.spawn(async move {
            client.unsubscribe_all().await;
            let _ = client.shutdown().await;
        });
    }

    pub(super) fn complete_pending_linked_device(
        &mut self,
        owner_pubkey: PublicKey,
        peer_device_id: String,
        session_state: SessionState,
        device_keys: Keys,
        app_keys_event: Event,
    ) -> anyhow::Result<()> {
        validate_link_authorization(&app_keys_event, owner_pubkey, &device_keys, &peer_device_id)?;
        let peer_device_id_for_history = peer_device_id.clone();
        let link_id_for_history = self
            .pending_linked_device
            .as_ref()
            .and_then(|pending| {
                parse_nostr_identity_device_approval_bootstrap(&pending.pairing_url, &[])
                    .ok()
                    .flatten()
            })
            .and_then(|bootstrap| PublicKey::parse(&bootstrap.request_npub).ok())
            .map(|key| key.to_hex());
        self.enter_batch();
        let result = (|| {
            // Keep the secure restore record until the complete account bundle is emitted. If
            // session import fails, relaunching can retry the same authenticated link.
            self.stop_pending_linked_device_inner(false);
            self.start_session_inner(owner_pubkey, None, device_keys.clone(), true, false, false)?;
            let retry_batch = self
                .protocol_engine
                .as_mut()
                .ok_or_else(|| anyhow::anyhow!("Link failed."))?
                .import_session_state(
                    owner_pubkey,
                    Some(peer_device_id),
                    session_state,
                    unix_now(),
                )?;
            let link_at = AppKeys::from_event(&app_keys_event)?
                .get_device(&device_keys.public_key())
                .map(|device| device.created_at)
                .ok_or_else(|| anyhow::anyhow!("Missing device authorization"))?;
            if let Some(link_id) = link_id_for_history {
                self.record_device_history_approver(&peer_device_id_for_history, link_at, link_id)?;
            }
            self.apply_app_keys_event(&app_keys_event)?;
            if self.logged_in.as_ref().is_none_or(|logged_in| {
                logged_in.authorization_state != LocalAuthorizationState::Authorized
            }) {
                anyhow::bail!("Link authorization is incomplete.");
            }
            self.emit_account_bundle_update(None, &device_keys);
            self.mark_mobile_push_dirty();
            self.process_protocol_engine_retry_batch("linked_device_import", retry_batch);
            self.request_protocol_subscription_refresh_forced();
            self.fetch_recent_protocol_state();
            self.persist_best_effort();
            self.rebuild_state();
            self.emit_state();
            Ok(())
        })();
        self.exit_batch();
        result
    }

    pub(super) fn remove_authorized_device(&mut self, device_pubkey_hex: &str) {
        let Some(logged_in) = self.logged_in.as_ref() else {
            self.state.toast = Some("Create or restore a profile first.".to_string());
            self.emit_state();
            return;
        };
        if logged_in.owner_keys.is_none() {
            self.state.toast = Some("Only the primary device can manage devices.".to_string());
            self.emit_state();
            return;
        }

        let Ok(device_pubkey) = parse_device_input(device_pubkey_hex) else {
            self.state.toast = Some("Invalid device key.".to_string());
            self.emit_state();
            return;
        };
        if device_pubkey == logged_in.device_keys.public_key() {
            self.state.toast = Some("The current device cannot remove itself.".to_string());
            self.emit_state();
            return;
        }

        self.remove_local_app_key_device(logged_in.owner_pubkey, device_pubkey);
        self.publish_local_app_keys();
        self.rebuild_persist_and_emit_state();
    }

    pub(super) fn acknowledge_revoked_device(&mut self) {
        if matches!(
            self.logged_in
                .as_ref()
                .map(|logged_in| logged_in.authorization_state),
            Some(LocalAuthorizationState::Revoked)
        ) {
            self.screen_stack.clear();
            self.rebuild_state();
            self.emit_state();
        }
    }

    pub(super) fn start_primary_session(
        &mut self,
        owner_keys: Keys,
        device_keys: Keys,
        allow_restore: bool,
        allow_protocol_restore: bool,
    ) -> anyhow::Result<()> {
        let owner_pubkey = owner_keys.public_key();
        self.push_debug_log(
            "session.start_primary",
            format!(
                "owner_pubkey={} allow_restore={} allow_protocol_restore={}",
                owner_pubkey.to_hex(),
                allow_restore,
                allow_protocol_restore,
            ),
        );
        self.start_session(
            owner_pubkey,
            Some(owner_keys),
            device_keys,
            allow_restore,
            allow_protocol_restore,
        )
    }

    pub(super) fn start_session(
        &mut self,
        owner_pubkey: OwnerPubkey,
        owner_keys: Option<Keys>,
        device_keys: Keys,
        allow_restore: bool,
        allow_protocol_restore: bool,
    ) -> anyhow::Result<()> {
        self.start_session_inner(
            owner_pubkey,
            owner_keys,
            device_keys,
            allow_restore,
            allow_protocol_restore,
            true,
        )
    }

    pub(super) fn start_session_inner(
        &mut self,
        owner_pubkey: OwnerPubkey,
        owner_keys: Option<Keys>,
        device_keys: Keys,
        allow_restore: bool,
        allow_protocol_restore: bool,
        emit_account_bundle: bool,
    ) -> anyhow::Result<()> {
        self.stop_remote_signer();
        self.pending_signer_login = None;
        self.app_store.bind_account(owner_pubkey)?;
        self.sync_observed_external_write_version();
        self.push_debug_log(
            "session.start",
            format!(
                "owner={} has_owner_keys={} allow_restore={} allow_protocol_restore={}",
                owner_pubkey.to_hex(),
                owner_keys.is_some(),
                allow_restore,
                allow_protocol_restore,
            ),
        );
        self.stop_pending_linked_device();
        self.stop_device_sync();
        self.stop_attachment_service();
        self.clear_update_sources();
        self.state.device_history_sync = None;
        self.private_contacts.reset();
        self.reset_pending_invite_acceptance();
        self.pending_private_invite_responses.clear();
        self.pending_private_invite_cleanup_retry = false;
        self.protocol_engine = None;
        if let Some(existing) = self.logged_in.take() {
            self.runtime.spawn(async move {
                existing.client.unsubscribe_all().await;
                let _ = existing.client.shutdown().await;
                drop(existing);
            });
        }

        self.clear_chats_and_deletions();
        self.active_chat_id = None;
        self.screen_stack.clear();
        self.owner_profiles.clear();
        self.profile_metadata_fetch_inflight.clear();
        self.app_keys.clear();
        self.reset_user_discovery_runtime();
        self.groups.clear();
        self.group_member_add_notice_ids.clear();
        self.chat_message_ttl_seconds.clear();
        self.recent_handshake_peers.clear();
        self.new_chat_notifications.clear();
        self.seen_event_ids.clear();
        self.seen_event_order.clear();
        self.typing_floor_secs.clear();
        self.protocol_subscription_runtime = ProtocolSubscriptionRuntime::default();
        self.reset_public_discovery();
        self.relay_transport_runtime = RelayTransportRuntime::default();
        self.relay_status.watch_generation = self.relay_status.watch_generation.wrapping_add(1);
        self.relay_status.watch_urls.clear();
        self.relay_status.by_url.clear();
        self.relay_connected_count = 0;
        self.all_relays_offline_since_secs = None;
        self.defer_owner_app_keys_publish = false;
        self.pending_relay_publishes.clear();
        self.pending_relay_publish_inflight.clear();
        self.debug_log.clear();
        self.debug_event_counters = DebugEventCounters::default();
        self.debug_snapshot.write_generation = self.debug_snapshot.write_generation.wrapping_add(1);
        self.debug_snapshot.write_inflight = false;
        self.debug_snapshot.write_dirty = false;
        self.next_message_id = 1;

        let persisted = if allow_restore {
            self.load_persisted().map_err(|error| {
                self.push_debug_log("session.restore_state.error", error.to_string());
                error
            })?
        } else {
            None
        };
        if allow_restore {
            self.restore_user_discovery_cache(owner_pubkey);
        } else if let Err(error) = self
            .app_store
            .replace_user_discovery(&UserDiscoveryCache::default())
        {
            self.push_debug_log("user.discovery.reset.error", error.to_string());
        }
        self.push_debug_log(
            "session.restore_state",
            format!("persisted_present={}", persisted.is_some()),
        );
        if let Some(persisted) = &persisted {
            self.active_chat_id = persisted.active_chat_id.clone();
            self.next_message_id = persisted.next_message_id.max(1);
            self.owner_profiles = persisted.owner_profiles.clone();
            self.chat_message_ttl_seconds = persisted.chat_message_ttl_seconds.clone();
            apply_persisted_preferences(&mut self.preferences, &persisted.preferences);
            self.restore_chat_mute_projection();
            self.restore_chat_pin_projection();
            self.seen_event_order = persisted
                .seen_event_ids
                .iter()
                .rev()
                .take(MAX_SEEN_EVENT_IDS)
                .cloned()
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            self.seen_event_ids = self.seen_event_order.iter().cloned().collect();
            self.app_keys = persisted
                .app_keys
                .iter()
                .cloned()
                .map(|entry| (entry.owner_pubkey_hex.clone(), entry))
                .collect();
            self.groups = persisted
                .groups
                .iter()
                .cloned()
                .map(|group| (group.group_id.clone(), group))
                .collect();
            self.group_pictures = persisted.group_pictures.clone();
            self.threads = persisted
                .threads
                .iter()
                .map(|thread| {
                    let updated_at_secs = thread.updated_at_secs.max(
                        thread
                            .messages
                            .iter()
                            .map(|message| message.created_at_secs)
                            .max()
                            .unwrap_or(0),
                    );
                    (
                        thread.chat_id.clone(),
                        ThreadRecord {
                            chat_id: thread.chat_id.clone(),
                            unread_count: thread.unread_count,
                            updated_at_secs,
                            messages: thread
                                .messages
                                .iter()
                                .map(chats::chat_message_from_persisted)
                                .collect(),
                            draft: thread.draft.clone(),
                        },
                    )
                })
                .collect();
            // Prime the typing floor from the most recent message we
            // restored for each chat. Without this, a typing rumor
            // delivered right after restart could re-arm an indicator
            // even though we already have a newer message on disk.
            self.typing_floor_secs = self
                .threads
                .iter()
                .filter_map(|(chat_id, thread)| {
                    thread
                        .messages
                        .last()
                        .map(|message| (chat_id.clone(), message.created_at_secs))
                })
                .collect();
        }
        let previous_authorization_state = if allow_protocol_restore {
            persisted
                .as_ref()
                .and_then(|state| state.authorization_state.clone())
                .map(LocalAuthorizationState::from)
        } else {
            None
        };

        let device_pubkey = device_keys.public_key();
        let should_defer_owner_app_keys_publish =
            owner_keys.is_some() && allow_restore && !allow_protocol_restore;
        if owner_keys.is_some() && !should_defer_owner_app_keys_publish {
            let current_device_labels = self.current_device_labels.clone();
            self.upsert_local_app_key_device_with_labels(
                owner_pubkey,
                device_pubkey,
                current_device_labels.as_ref(),
                true,
            );
        }
        self.defer_owner_app_keys_publish = should_defer_owner_app_keys_publish;

        let storage = Arc::new(SqliteStorageAdapter::new(
            self.app_store.shared(),
            owner_pubkey.to_hex(),
            device_pubkey.to_hex(),
        )) as Arc<dyn StorageAdapter>;
        let restore_guard = if allow_restore {
            Some(self.startup_restore.begin(self.app_store.shared())?)
        } else {
            None
        };
        let restored = (|| -> anyhow::Result<ProtocolEngine> {
            self.restore_chat_invites(storage.as_ref())?;

            let mut engine = ProtocolEngine::load_or_create_for_local_device(
                storage,
                owner_pubkey,
                &device_keys,
            )?;
            engine.enable_background_history_recovery_pacing();
            // No restored intent may reach discovery or encryption before the
            // durable privacy migration completes, including interrupted startup.
            self.retire_legacy_private_contact_intents(&mut engine, owner_pubkey)?;
            if let Some(owner_keys) = owner_keys.as_ref() {
                engine.authenticate_local_owner_for_sending(owner_keys)?;
            }
            Ok(engine)
        })();
        let protocol_engine = match restore_guard {
            Some(guard) => guard.finish(restored)?,
            None => restored?,
        };
        self.protocol_engine = Some(protocol_engine);

        let authorization_state = self.restored_local_authorization_state(
            owner_keys.as_ref(),
            owner_pubkey,
            device_pubkey,
            previous_authorization_state,
        );
        if let Some(chat_id) = self.active_chat_id.clone() {
            self.screen_stack = vec![Screen::Chat { chat_id }];
        }

        let client = Client::new(device_keys.clone());
        let relay_urls = relay_urls_from_strings(&self.preferences.nostr_relay_urls);
        self.start_notifications_loop(client.clone());

        self.clear_request_decisions_cache();
        self.logged_in = Some(LoggedInState {
            owner_pubkey,
            owner_keys: owner_keys.clone(),
            device_keys: device_keys.clone(),
            client,
            relay_urls,
            authorization_state,
        });
        if let Err(error) = self.restore_device_sync_record_projection() {
            // The outer restore action may emit an error snapshot. Do not let
            // that snapshot advertise an account whose projections did not save.
            // Durable heads and the protocol delivery journal remain for retry.
            let _guard = self.runtime.enter();
            self.logged_in = None;
            return Err(error);
        }
        self.migrate_legacy_blocks();
        self.migrate_name_approvals();
        self.reset_direct_chat_capability_runtime();
        self.prune_orphaned_pending_private_invite_responses();
        self.refresh_local_authorization_state();
        self.reconcile_device_sync();
        self.push_debug_log(
            "session.authorization",
            format!(
                "state={authorization_state:?} owner={} device={}",
                owner_pubkey.to_hex(),
                device_pubkey.to_hex()
            ),
        );
        if emit_account_bundle {
            self.emit_account_bundle_update(owner_keys.as_ref(), &device_keys);
        }
        if self.suspended {
            self.pending_session_startup_follow_up = true;
            self.rebuild_state();
            self.emit_state();
        } else if allow_restore {
            self.pending_session_startup_follow_up = false;
            self.rebuild_state();
            self.emit_state();
            if !self.queue_session_startup_follow_up() {
                self.run_session_startup_follow_up();
            }
        } else {
            self.pending_session_startup_follow_up = false;
            self.run_session_startup_follow_up();
        }
        Ok(())
    }

    fn queue_session_startup_follow_up(&self) -> bool {
        self.core_sender
            .send(CoreMsg::Internal(Box::new(
                InternalEvent::SessionStartupFollowUp,
            )))
            .is_ok()
    }

    pub(super) fn run_session_startup_follow_up(&mut self) {
        let Some(logged_in) = self.logged_in.as_ref() else {
            return;
        };
        let owner_pubkey = logged_in.owner_pubkey;

        self.ingest_restored_app_keys_for_protocol();
        self.retry_all_pending_private_invite_responses();
        self.load_pending_relay_publish_queue(owner_pubkey);
        self.start_private_contact_sync();
        self.timers.protocol_reconnect = self.timers.protocol_reconnect.saturating_add(1);
        self.timers.protocol_liveness = self.timers.protocol_liveness.saturating_add(1);
        self.start_relay_status_watchers();
        self.schedule_session_connect();
        self.request_user_discovery_refresh(true);
        self.republish_local_identity_artifacts();
        self.drain_pending_mobile_push_events();
        self.retry_protocol_engine_pending_work("session_start");
        self.retry_pending_relay_publishes("session_start");
        self.schedule_next_message_expiry();
        self.schedule_chat_mute_expiry();
        self.request_protocol_subscription_refresh();
        self.fetch_recent_protocol_state();
        self.refresh_protocol_sync_busy();
        self.rebuild_persist_and_emit_state();
        self.schedule_tracked_peer_catch_up(Duration::from_secs(RESUBSCRIBE_CATCH_UP_DELAY_SECS));
    }

    fn ingest_restored_app_keys_for_protocol(&mut self) {
        let existing_app_keys = self.app_keys.values().cloned().collect::<Vec<_>>();
        let mut app_keys_retry_batch = ProtocolRetryBatch::default();
        for app_keys in existing_app_keys {
            let Ok(owner) = PublicKey::parse(&app_keys.owner_pubkey_hex) else {
                continue;
            };
            if let Some(protocol_engine) = self.protocol_engine.as_mut() {
                if let Ok(batch) = protocol_engine.ingest_app_keys_snapshot(
                    owner,
                    known_app_keys_to_ndr(&app_keys),
                    app_keys.created_at_secs,
                ) {
                    Self::append_protocol_retry_batch(&mut app_keys_retry_batch, batch);
                }
            }
        }
        self.process_protocol_engine_retry_batch("session_start_app_keys", app_keys_retry_batch);
    }

    fn load_pending_relay_publish_queue(&mut self, owner_pubkey: PublicKey) {
        let owner_pubkey_hex = owner_pubkey.to_hex();
        match self
            .app_store
            .prune_superseded_protocol_invite_response_publishes(&owner_pubkey_hex)
        {
            Ok(pruned) if pruned > 0 => {
                self.push_debug_log(
                    "publish.runtime.queue",
                    format!("pruned_superseded_protocol_bootstrap={pruned}"),
                );
            }
            Err(error) => {
                self.push_debug_log(
                    "publish.runtime.queue",
                    format!("bootstrap_prune_failed={error}"),
                );
            }
            _ => {}
        }
        match self
            .app_store
            .prune_pending_relay_control_publishes_to_limit(
                &owner_pubkey_hex,
                PENDING_RELAY_CONTROL_PUBLISH_MAX_ROWS,
            ) {
            Ok(pruned) if pruned > 0 => {
                self.push_debug_log(
                    "publish.runtime.queue",
                    format!(
                        "pruned_control_backlog={pruned} max={PENDING_RELAY_CONTROL_PUBLISH_MAX_ROWS}"
                    ),
                );
            }
            Err(error) => {
                self.push_debug_log(
                    "publish.runtime.queue",
                    format!("control_backlog_prune_failed={error}"),
                );
            }
            _ => {}
        }
        match self
            .app_store
            .load_pending_relay_publishes(&owner_pubkey_hex)
        {
            Ok(pending) => {
                let pending = pending
                    .into_iter()
                    .filter(|pending| {
                        let allowed = serde_json::from_str::<Event>(&pending.event_json)
                            .is_ok_and(|event| self.pending_publication_allowed(pending, &event));
                        if !allowed {
                            self.quarantine_private_publication(pending);
                        }
                        if !allowed {
                            return false;
                        }
                        let obsolete = serde_json::from_str::<Event>(&pending.event_json)
                            .is_ok_and(|event| {
                                private_contacts::obsolete_private_contact_event(&event)
                            });
                        if obsolete {
                            let _ = self
                                .app_store
                                .delete_pending_relay_publish(&pending.event_id);
                        }
                        !obsolete
                            && !serde_json::from_str::<Event>(&pending.event_json).is_ok_and(
                                |event| {
                                    private_device_labels::obsolete_private_app_keys_event(&event)
                                },
                            )
                    })
                    .collect::<Vec<_>>();
                self.pending_relay_publishes = pending
                    .into_iter()
                    .map(|pending| (pending.event_id.clone(), pending))
                    .collect();
                let restored_messages = self
                    .threads
                    .iter()
                    .flat_map(|(chat_id, thread)| {
                        thread
                            .messages
                            .iter()
                            .map(|message| (chat_id.clone(), message.id.clone()))
                    })
                    .collect::<Vec<_>>();
                for (chat_id, message_id) in restored_messages {
                    self.sync_message_delivery_trace(&chat_id, &message_id);
                }
            }
            Err(error) => {
                self.push_debug_log("publish.runtime.queue", format!("load_failed={error}"));
            }
        }
    }

    #[cfg(test)]
    pub(super) fn upsert_local_app_key_device(
        &mut self,
        owner: PublicKey,
        device: PublicKey,
    ) -> bool {
        self.upsert_local_app_key_device_with_labels(owner, device, None, true)
    }

    pub(super) fn upsert_local_app_key_device_with_labels(
        &mut self,
        owner: PublicKey,
        device: PublicKey,
        labels: Option<&CurrentDeviceLabels>,
        create_if_missing: bool,
    ) -> bool {
        let owner_hex = owner.to_hex();
        let now = unix_now().get();
        if !self.app_keys.contains_key(&owner_hex) && !create_if_missing {
            return false;
        }
        let entry = self
            .app_keys
            .entry(owner_hex.clone())
            .or_insert_with(|| KnownAppKeys {
                owner_pubkey_hex: owner_hex,
                created_at_secs: now,
                devices: Vec::new(),
            });
        let device_hex = device.to_hex();
        if let Some(existing) = entry
            .devices
            .iter()
            .position(|existing| existing.identity_pubkey_hex == device_hex)
        {
            let Some(labels) = labels else {
                return false;
            };
            let Some(existing) = entry.devices.get_mut(existing) else {
                return false;
            };
            if existing.device_label == labels.device_label
                && existing.client_label == labels.client_label
            {
                return false;
            }
            let next_created_at = next_app_keys_created_at(now, entry.created_at_secs);
            existing.device_label = labels.device_label.clone();
            existing.client_label = labels.client_label.clone();
            existing.label_updated_at_secs = next_created_at;
            entry.created_at_secs = next_created_at;
            return true;
        }
        let next_created_at = next_app_keys_created_at(now, entry.created_at_secs);
        entry.devices.push(KnownAppKeyDevice {
            identity_pubkey_hex: device_hex,
            created_at_secs: next_created_at,
            device_label: labels.and_then(|labels| labels.device_label.clone()),
            client_label: labels.and_then(|labels| labels.client_label.clone()),
            label_updated_at_secs: labels.map(|_| next_created_at).unwrap_or_default(),
        });
        entry.created_at_secs = next_created_at;
        entry
            .devices
            .sort_by(|left, right| left.identity_pubkey_hex.cmp(&right.identity_pubkey_hex));
        true
    }

    pub(super) fn apply_current_device_labels_to_local_app_keys(
        &mut self,
        create_if_missing: bool,
    ) -> bool {
        let Some(labels) = self.current_device_labels.clone() else {
            return false;
        };
        let Some(logged_in) = self.logged_in.as_ref() else {
            return false;
        };
        if logged_in.owner_keys.is_none() {
            // A linked device may describe itself, but cannot create membership
            // or advance the owner's authorization revision.
            let Some(known) = self.app_keys.get_mut(&logged_in.owner_pubkey.to_hex()) else {
                return false;
            };
            let Some(device) = known.devices.iter_mut().find(|device| {
                device.identity_pubkey_hex == logged_in.device_keys.public_key().to_hex()
            }) else {
                return false;
            };
            if device.device_label == labels.device_label
                && device.client_label == labels.client_label
            {
                return false;
            }
            device.device_label = labels.device_label;
            device.client_label = labels.client_label;
            device.label_updated_at_secs = unix_now()
                .get()
                .max(device.label_updated_at_secs.saturating_add(1));
            return true;
        }
        self.upsert_local_app_key_device_with_labels(
            logged_in.owner_pubkey,
            logged_in.device_keys.public_key(),
            Some(&labels),
            create_if_missing,
        )
    }

    pub(super) fn apply_current_device_labels_to_known_app_keys(
        &self,
        known: &mut KnownAppKeys,
        device_pubkey: PublicKey,
    ) -> bool {
        let Some(labels) = self.current_device_labels.as_ref() else {
            return false;
        };
        let device_hex = device_pubkey.to_hex();
        let Some(device) = known
            .devices
            .iter_mut()
            .find(|device| device.identity_pubkey_hex == device_hex)
        else {
            return false;
        };
        if device.device_label == labels.device_label && device.client_label == labels.client_label
        {
            return false;
        }
        let next_created_at = next_app_keys_created_at(unix_now().get(), known.created_at_secs);
        device.device_label = labels.device_label.clone();
        device.client_label = labels.client_label.clone();
        device.label_updated_at_secs = next_created_at;
        known.created_at_secs = next_created_at;
        true
    }

    pub(super) fn remove_local_app_key_device(&mut self, owner: PublicKey, device: PublicKey) {
        let previous = self.app_keys.get(&owner.to_hex()).cloned();
        if let Some(mut next) = previous.clone() {
            next.devices
                .retain(|candidate| candidate.identity_pubkey_hex != device.to_hex());
            if let Err(error) =
                self.invalidate_removed_device_history(owner, previous.as_ref(), &next)
            {
                self.state.toast = Some("Could not remove device. Try again.".into());
                self.push_debug_log("device_sync.history_revoke.error", error.to_string());
                return;
            }
        }
        if let Some(entry) = self.app_keys.get_mut(&owner.to_hex()) {
            let latest_device_created_at = entry
                .devices
                .iter()
                .map(|candidate| {
                    candidate
                        .created_at_secs
                        .max(candidate.label_updated_at_secs)
                })
                .max()
                .unwrap_or_default();
            entry
                .devices
                .retain(|candidate| candidate.identity_pubkey_hex != device.to_hex());
            entry.created_at_secs = next_removed_app_keys_created_at(
                unix_now().get(),
                entry.created_at_secs,
                latest_device_created_at,
            );
        }
    }
}

pub(super) fn device_approval_bootstrap_label(label: &str) -> Option<String> {
    let label = normalize_device_label(label)?;
    let mut end = label
        .len()
        .min(NOSTR_IDENTITY_DEVICE_APPROVAL_LABEL_MAX_BYTES);
    while !label.is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    let bounded = label[..end].trim_end();
    (!bounded.is_empty()).then(|| bounded.to_string())
}

pub(super) fn device_approval_pairing_invite(
    device_app_key_pubkey: PublicKey,
    request_secret: &str,
) -> anyhow::Result<Invite> {
    let secret = URL_SAFE_NO_PAD
        .decode(request_secret)
        .map_err(|error| anyhow::anyhow!("invalid device approval request secret: {error}"))?;
    if secret.len() != 32 {
        anyhow::bail!("device approval request secret must be 32 bytes");
    }
    let secret_hex = secret
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    deterministic_link_invite_for_device(device_app_key_pubkey, &secret_hex)
        .map_err(anyhow::Error::from)
}

pub(super) fn nostr_identity_profile_id_for_owner(owner_pubkey: PublicKey) -> NostrIdentityId {
    use sha2::{Digest, Sha256};

    let mut digest = Sha256::new();
    digest.update(b"iris-chat-rs:nostr-identity-profile-id:v1\n");
    digest.update(owner_pubkey.to_hex().as_bytes());
    let hash = digest.finalize();
    let mut bytes = [0u8; 16];
    for (target, source) in bytes.iter_mut().zip(hash.iter()) {
        *target = *source;
    }
    NostrIdentityId::from_uuid(uuid::Uuid::from_bytes(bytes))
}
