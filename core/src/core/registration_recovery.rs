use super::*;
use nostr::RelayMessage;

impl AppCore {
    pub(super) fn recover_deferred_owner_registration(&mut self) {
        let generation = self.relay_status.watch_generation;
        if !self.defer_owner_app_keys_publish
            || self.owner_registration_lookup_generation == Some(generation)
        {
            return;
        }
        let Some(login) = self
            .logged_in
            .as_ref()
            .filter(|login| login.owner_keys.is_some())
        else {
            return;
        };
        let owner = login.owner_pubkey;
        let device = login.device_keys.public_key();
        let client = login.client.clone();
        let tx = self.core_sender.clone();
        self.owner_registration_lookup_generation = Some(generation);
        self.runtime.spawn(async move {
            let mut jobs = tokio::task::JoinSet::new();
            for relay in client
                .relays()
                .await
                .into_values()
                .filter(|relay| relay.status() == RelayStatus::Connected)
            {
                jobs.spawn(async move {
                    let mut notices = relay.notifications();
                    let id = SubscriptionId::generate();
                    let filters = vec![
                        Filter::new()
                            .kind(Kind::Custom(APP_KEYS_EVENT_KIND as u16))
                            .author(owner),
                        Filter::new()
                            .kind(Kind::Custom(30078))
                            .author(owner)
                            .identifier("double-ratchet/app-keys"),
                    ];
                    if relay
                        .subscribe_with_id(id.clone(), filters, SubscribeOptions::default())
                        .await
                        .is_err()
                    {
                        return (false, Vec::new());
                    }
                    let mut events = Vec::new();
                    let mut completed = false;
                    // Wait up to 5s for EOSE; after EOSE, keep a short grace window
                    // for delayed results without blocking restore/CLI for the full 5s.
                    // A timeout without EOSE is a failed lookup, never an empty roster.
                    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
                    let mut eose_deadline: Option<tokio::time::Instant> = None;
                    loop {
                        let wait_until = eose_deadline.map_or(deadline, |d| d.min(deadline));
                        let Ok(Ok(notice)) =
                            tokio::time::timeout_at(wait_until, notices.recv()).await
                        else {
                            break;
                        };
                        match notice {
                            RelayNotification::Message {
                                message:
                                    RelayMessage::Event {
                                        subscription_id,
                                        event,
                                    },
                            } if subscription_id.as_ref() == &id => {
                                events.push(event.into_owned())
                            }
                            RelayNotification::Message {
                                message: RelayMessage::EndOfStoredEvents(subscription_id),
                            } if subscription_id.as_ref() == &id => {
                                completed = true;
                                eose_deadline.get_or_insert_with(|| {
                                    tokio::time::Instant::now() + Duration::from_millis(250)
                                });
                            }
                            _ => {}
                        }
                    }
                    let _ = relay.unsubscribe(&id).await;
                    (completed, events)
                });
            }
            let queried = jobs.len();
            let mut completed = 0;
            let mut events = Vec::new();
            while let Some(result) = jobs.join_next().await {
                if let Ok((success, found)) = result {
                    completed += usize::from(success);
                    events.extend(found);
                }
            }
            let _ = tx.send(CoreMsg::Internal(Box::new(
                InternalEvent::OwnerRegistrationLookupFinished {
                    generation,
                    owner,
                    device,
                    completed,
                    queried,
                    events,
                },
            )));
        });
    }

    pub(super) fn complete_owner_registration_lookup(
        &mut self,
        generation: u64,
        owner: PublicKey,
        device: PublicKey,
        completed: usize,
        queried: usize,
        events: Vec<Event>,
    ) {
        if generation != self.relay_status.watch_generation {
            return;
        }
        self.owner_registration_lookup_generation = None;
        if !self.defer_owner_app_keys_publish
            || !self.logged_in.as_ref().is_some_and(|login| {
                login.owner_pubkey == owner
                    && login.device_keys.public_key() == device
                    && login.owner_keys.is_some()
            })
        {
            return;
        }
        // Check every connected server, requiring corroboration when more than
        // one is configured. Offline or incomplete reads leave recovery pending.
        let required_servers = self
            .logged_in
            .as_ref()
            .map_or(1, |login| login.relay_urls.len().clamp(1, 2));
        if queried == 0 || completed != queried || completed < required_servers {
            self.push_debug_log(
                "registration.recovery.pending",
                format!("completed={completed} queried={queried}"),
            );
            // If additional message servers connected while this lookup was in
            // flight, start a fresh lookup immediately instead of staying stuck.
            if self.relay_connected_count > queried as u64 {
                self.recover_deferred_owner_registration();
            }
            return;
        }
        let owner_keys = self
            .logged_in
            .as_ref()
            .and_then(|login| login.owner_keys.as_ref());
        let Some((mut registration, mut observed_at)) =
            recovered_owner_registration(owner, owner_keys, &events)
        else {
            self.push_debug_log(
                "registration.recovery.pending",
                "conflicting registration heads",
            );
            return;
        };
        let current_known = self.app_keys.get(&owner.to_hex()).cloned();
        if let Some(known) = current_known.as_ref() {
            if known.created_at_secs > observed_at {
                // A newer persisted or observed roster remains authoritative over older network data.
                registration = known_app_keys_to_ndr(known);
                observed_at = known.created_at_secs;
            } else if known.created_at_secs == observed_at && observed_at > 0 {
                let known_ndr = known_app_keys_to_ndr(known);
                let device_set = |keys: &AppKeys| {
                    keys.get_all_devices()
                        .into_iter()
                        .map(|entry| entry.identity_pubkey)
                        .collect::<std::collections::BTreeSet<_>>()
                };
                if device_set(&known_ndr) != device_set(&registration) {
                    self.push_debug_log(
                        "registration.recovery.pending",
                        "conflicting registration heads",
                    );
                    return;
                }
                preserve_known_app_key_labels(Some(known), &mut registration);
            }
        }
        registration.add_device(DeviceEntry::new(device, unix_now().get()));
        let mut known = known_app_keys_from_ndr(
            owner,
            &registration,
            next_app_keys_created_at(unix_now().get(), observed_at),
        );
        self.apply_current_device_labels_to_known_app_keys(&mut known, device);
        self.app_keys.insert(owner.to_hex(), known);
        self.bump_user_discovery_revision();
        self.defer_owner_app_keys_publish = false;
        self.publish_local_app_keys_snapshot_only("restore_registration_recovery");
        self.migrate_verified_device_owner_threads(owner, &registration);
        self.refresh_local_authorization_state();
        if !self.state.busy.restoring_session {
            self.reconcile_device_sync();
        }
        self.request_protocol_subscription_refresh();
        self.mark_mobile_push_dirty();
        self.retry_protocol_engine_pending_work("restore_registration_recovery");
        self.retry_pending_private_invite_responses(owner);
        self.resume_pending_outgoing_invite_acceptance(owner);
        if self.device_sync_tracks_app_keys_owner(owner) {
            self.broadcast_device_sync_snapshot();
        }
        if !self.fips_nearby_links.is_empty() || !self.recent_nearby_peers.is_empty() {
            self.emit_fips_nearby_peers();
        }
        self.push_debug_log(
            "registration.recovery.queued",
            format!("checked_servers={completed}"),
        );
        self.rebuild_persist_and_emit_state();
    }
}

fn recovered_owner_registration(
    owner: PublicKey,
    owner_keys: Option<&Keys>,
    events: &[Event],
) -> Option<(AppKeys, u64)> {
    let valid = events.iter().filter(|event| {
        event.pubkey == owner
            && event.verify().is_ok()
            && event.created_at.as_secs() <= unix_now().get().saturating_add(300)
    });
    let mut current = valid
        .clone()
        .filter_map(|event| {
            let keys = owner_keys
                .and_then(|keys| AppKeys::from_event_with_labels(event, keys).ok())
                .or_else(|| AppKeys::from_event(event).ok())?;
            Some((event, keys))
        })
        .collect::<Vec<_>>();
    current.sort_by_key(|(event, _)| event.created_at);
    if let Some((head, keys)) = current.last() {
        let devices = |keys: &AppKeys| {
            keys.get_all_devices()
                .into_iter()
                .map(|device| device.identity_pubkey)
                .collect::<std::collections::BTreeSet<_>>()
        };
        if current.iter().any(|(event, other)| {
            event.created_at == head.created_at && devices(other) != devices(keys)
        }) {
            return None;
        }
        return Some((keys.clone(), head.created_at.as_secs()));
    }
    let legacy = valid
        .filter(|event| {
            event.kind == Kind::Custom(30078)
                && event
                    .tags
                    .iter()
                    .any(|tag| tag.as_slice() == ["d", "double-ratchet/app-keys"])
        })
        .max_by_key(|event| event.created_at);
    let devices = legacy
        .into_iter()
        .flat_map(|event| event.tags.iter())
        .filter_map(|tag| {
            let values = tag.as_slice();
            if values.first().map(String::as_str) != Some("device") {
                return None;
            }
            Some(DeviceEntry::new(
                PublicKey::parse(values.get(1)?).ok()?,
                values.get(2)?.parse().ok()?,
            ))
        })
        .collect();
    Some((
        AppKeys::new(devices),
        legacy.map_or(0, |event| event.created_at.as_secs()),
    ))
}
