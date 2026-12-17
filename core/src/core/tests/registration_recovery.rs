use super::*;

pub(super) fn deferred_registration_core(label: &str) -> (AppCore, Keys, Keys) {
    let owner = Keys::generate();
    let device = Keys::generate();
    let mut core = logged_in_test_core(label, &owner, &device);
    core.app_keys.remove(&owner.public_key().to_hex());
    core.defer_owner_app_keys_publish = true;
    (core, owner, device)
}

#[test]
fn restored_account_registers_after_completed_empty_server_lookup() {
    let (mut core, owner, device) = deferred_registration_core("empty-registration-recovery");
    core.complete_owner_registration_lookup(
        core.relay_status.watch_generation,
        owner.public_key(),
        device.public_key(),
        1,
        1,
        vec![],
    );
    assert!(!core.defer_owner_app_keys_publish);
    let own = &core.app_keys[&owner.public_key().to_hex()];
    assert_eq!(own.devices.len(), 1);
    assert_eq!(
        own.devices[0].identity_pubkey_hex,
        device.public_key().to_hex()
    );
    let published = core
        .pending_relay_publishes
        .values()
        .find(|pending| pending.label == "app-keys")
        .expect("registration must be queued durably");
    let event: Event = serde_json::from_str(&published.event_json).unwrap();
    assert!(event.verify().is_ok());
    assert!(AppKeys::from_event(&event)
        .unwrap()
        .get_device(&device.public_key())
        .is_some());
}

#[test]
fn incomplete_registration_lookup_never_publishes_an_empty_replacement() {
    let (mut core, owner, device) = deferred_registration_core("incomplete-registration-recovery");
    for (completed, queried) in [(0, 0), (0, 1), (1, 2)] {
        core.complete_owner_registration_lookup(
            core.relay_status.watch_generation,
            owner.public_key(),
            device.public_key(),
            completed,
            queried,
            vec![],
        );
        assert!(core.defer_owner_app_keys_publish);
        assert!(!core.app_keys.contains_key(&owner.public_key().to_hex()));
    }
}

#[test]
fn registration_recovery_migrates_signed_legacy_devices_without_reviving_current_revocations() {
    let (mut core, owner, device) = deferred_registration_core("legacy-registration-recovery");
    let old_device = Keys::generate();
    let legacy = EventBuilder::new(Kind::Custom(30078), "")
        .tags([
            nostr::Tag::parse(["d", "double-ratchet/app-keys"]).unwrap(),
            nostr::Tag::parse(vec![
                "device".to_string(),
                old_device.public_key().to_hex(),
                "10".to_string(),
            ])
            .unwrap(),
        ])
        .custom_created_at(Timestamp::from_secs(10))
        .sign_with_keys(&owner)
        .unwrap();
    core.complete_owner_registration_lookup(
        core.relay_status.watch_generation,
        owner.public_key(),
        device.public_key(),
        1,
        1,
        vec![legacy.clone()],
    );
    assert_eq!(core.app_keys[&owner.public_key().to_hex()].devices.len(), 2);

    let current = AppKeys::new(vec![])
        .get_encrypted_event_at(&owner, 20)
        .unwrap()
        .sign_with_keys(&owner)
        .unwrap();
    core.app_keys.remove(&owner.public_key().to_hex());
    core.defer_owner_app_keys_publish = true;
    core.complete_owner_registration_lookup(
        core.relay_status.watch_generation,
        owner.public_key(),
        device.public_key(),
        1,
        1,
        vec![legacy, current],
    );
    let devices = &core.app_keys[&owner.public_key().to_hex()].devices;
    assert_eq!(
        devices.len(),
        1,
        "current revocation must win over a legacy device list"
    );
    assert_eq!(devices[0].identity_pubkey_hex, device.public_key().to_hex());
}

#[test]
fn stale_registration_lookup_cannot_register_a_different_session() {
    let (mut core, owner, device) = deferred_registration_core("stale-registration-recovery");
    core.complete_owner_registration_lookup(
        core.relay_status.watch_generation.wrapping_add(1),
        owner.public_key(),
        device.public_key(),
        1,
        1,
        vec![],
    );
    assert!(core.defer_owner_app_keys_publish);
    core.complete_owner_registration_lookup(
        core.relay_status.watch_generation,
        owner.public_key(),
        Keys::generate().public_key(),
        1,
        1,
        vec![],
    );
    assert!(core.defer_owner_app_keys_publish);
}

#[test]
fn restored_account_invite_waits_for_local_approval_then_resumes_automatically() {
    for same_key_peer in [false, true] {
        let (mut sender, owner, device) = deferred_registration_core("restore-invite-approval");
        let peer_owner = Keys::generate();
        let peer_device = if same_key_peer {
            peer_owner.clone()
        } else {
            Keys::generate()
        };
        let mut peer = logged_in_test_core("restore-invite-peer", &peer_owner, &peer_device);
        let invite = create_private_invite_for_test(&mut peer);
        prove_invite_owner(&mut sender, &peer_owner, &peer_device, 10);
        sender.pending_relay_publishes.clear();
        sender.handle_action(AppAction::AcceptInvite {
            invite_input: invite,
        });
        assert!(
            pending_events_with_kind(&sender, INVITE_RESPONSE_KIND).is_empty(),
            "an imported account must not send an unprovable device claim"
        );
        assert!(sender.pending_outgoing_invite_acceptance.is_some());
        sender.complete_owner_registration_lookup(
            sender.relay_status.watch_generation,
            owner.public_key(),
            device.public_key(),
            1,
            1,
            vec![],
        );
        assert!(sender.pending_outgoing_invite_acceptance.is_none());
        let response = pending_events_with_kind(&sender, INVITE_RESPONSE_KIND)
            .into_iter()
            .next()
            .unwrap();
        assert!(response
            .tags
            .iter()
            .any(|tag| tag.as_slice()[0] == "owner-proof"));
        peer.handle_relay_event(response);
        assert_eq!(
            active_session_device_pubkeys(&peer, owner.public_key()),
            vec![device.public_key()]
        );
    }
}

#[test]
fn restored_account_publishes_verifiable_registration_to_empty_local_relay() {
    let relay = crate::local_relay::TestRelay::start();
    let temp = tempfile::TempDir::new().unwrap();
    let owner = Keys::generate();
    let device = Keys::generate();
    let (mut core, rx) = profile_restart_core(temp.path(), &relay);
    core.start_primary_session(owner.clone(), device.clone(), true, false)
        .unwrap();
    assert!(core.defer_owner_app_keys_publish);
    let receiver_owner = Keys::generate();
    let receiver_device = Keys::generate();
    let mut receiver = logged_in_test_core(
        "registration-recovery-recipient",
        &receiver_owner,
        &receiver_device,
    );
    let invite = receiver
        .protocol_engine
        .as_ref()
        .unwrap()
        .local_invite()
        .unwrap();
    let (mut sending_session, response) = invite
        .accept_with_owner(
            device.public_key(),
            device.secret_key().to_secret_bytes(),
            Some(device.public_key().to_hex()),
            Some(owner.public_key()),
        )
        .unwrap();
    receiver.handle_relay_event(invite_response_event(&response).unwrap());
    let plan = sending_session
        .plan_send(
            b"previously missing message",
            NdrUnixSeconds(unix_now().get()),
        )
        .unwrap();
    let message = message_event(&sending_session.apply_send(plan).envelope).unwrap();
    receiver.handle_relay_event(message);
    assert!(!receiver
        .threads
        .get(&owner.public_key().to_hex())
        .is_some_and(|thread| thread
            .messages
            .iter()
            .any(|message| message.body == "previously missing message")));
    wait_for_profile_restart(&mut core, &rx, |core| {
        !core.defer_owner_app_keys_publish
            && relay_events(&relay).iter().any(|event| {
                event.pubkey == owner.public_key() && AppKeys::from_event(event).is_ok()
            })
    });
    let events = relay_events(&relay);
    let registration = events
        .iter()
        .find(|event| event.pubkey == owner.public_key() && AppKeys::from_event(event).is_ok())
        .unwrap();
    assert!(registration.verify().is_ok());
    assert!(AppKeys::from_event(registration)
        .unwrap()
        .get_device(&device.public_key())
        .is_some());
    receiver.handle_relay_event(registration.clone());
    assert!(receiver.threads[&owner.public_key().to_hex()].messages.iter().any(|message| message.body == "previously missing message"),
        "verified registration must release the previously blocked chat message without resending it");
}

#[test]
fn restored_account_ignores_out_of_order_stale_app_keys_until_lookup_completes_without_revoking_phone(
) {
    let owner = Keys::generate();
    let old_device = Keys::generate();
    let phone_device = Keys::generate();
    let desktop_device = Keys::generate();

    let now = unix_now().get();
    let stale_roster_event = AppKeys::new(vec![DeviceEntry::new(old_device.public_key(), now - 200)])
        .get_event_at(owner.public_key(), now - 100)
        .sign_with_keys(&owner)
        .unwrap();
    let current_roster_event = AppKeys::new(vec![
        DeviceEntry::new(old_device.public_key(), now - 200),
        DeviceEntry::new(phone_device.public_key(), now - 50),
    ])
    .get_event_at(owner.public_key(), now - 20)
    .sign_with_keys(&owner)
    .unwrap();

    // Existing authorized phone device with the current roster.
    let mut phone = logged_in_test_core("phone-survives-desktop-login", &owner, &phone_device);
    phone
        .apply_app_keys_event(&current_roster_event)
        .expect("phone current roster");
    assert_eq!(
        phone.logged_in.as_ref().unwrap().authorization_state,
        LocalAuthorizationState::Authorized
    );

    // Desktop signs in with the account secret key (deferred registration recovery).
    let (update_tx, update_rx) = flume::unbounded();
    let temp_dir = tempfile::TempDir::new().expect("temp dir");
    let mut desktop = AppCore::new(
        update_tx,
        flume::unbounded().0,
        temp_dir.path().to_string_lossy().to_string(),
        Arc::new(RwLock::new(AppState::empty())),
    );
    desktop
        .start_primary_session(owner.clone(), desktop_device.clone(), true, false)
        .expect("desktop restore session");
    while update_rx.try_recv().is_ok() {}
    desktop.pending_relay_publishes.clear();

    // Relay delivers the older historical AppKeys snapshot BEFORE the newer one.
    desktop
        .apply_app_keys_event(&stale_roster_event)
        .expect("apply stale event while deferred");
    assert!(
        desktop.defer_owner_app_keys_publish,
        "single out-of-order AppKeys event must not prematurely publish and end registration recovery"
    );
    assert!(
        desktop
            .pending_relay_publishes
            .values()
            .all(|pending| pending.label != "app-keys"),
        "desktop must not publish a stale merged roster that omits the phone"
    );
    assert!(
        update_rx.try_iter().all(|update| match update {
            AppUpdate::NearbyPublishedEvent { event_json, .. } => serde_json::from_str::<Event>(
                &event_json
            )
            .map(|event| !is_app_keys_event(&event))
            .unwrap_or(true),
            _ => true,
        }),
        "desktop must not emit a nearby AppKeys event before registration lookup completes"
    );
    assert_eq!(
        desktop.logged_in.as_ref().unwrap().authorization_state,
        LocalAuthorizationState::Authorized
    );

    // Now registration lookup completes across relays with both historical and current events.
    let required = desktop
        .logged_in
        .as_ref()
        .unwrap()
        .relay_urls
        .len()
        .clamp(1, 2);
    desktop.complete_owner_registration_lookup(
        desktop.relay_status.watch_generation,
        owner.public_key(),
        desktop_device.public_key(),
        required,
        required,
        vec![stale_roster_event, current_roster_event],
    );
    assert!(!desktop.defer_owner_app_keys_publish);

    let published_record = desktop
        .pending_relay_publishes
        .values()
        .find(|pending| pending.label == "app-keys")
        .expect("merged registration published");
    let published_event: Event = serde_json::from_str(&published_record.event_json).unwrap();
    let published_roster = AppKeys::from_event(&published_event).unwrap();
    assert!(
        published_roster
            .get_device(&phone_device.public_key())
            .is_some(),
        "desktop registration must preserve the existing phone device"
    );
    assert!(
        published_roster
            .get_device(&desktop_device.public_key())
            .is_some(),
        "desktop registration must include the new desktop device"
    );

    // Phone receives desktop's published roster and MUST remain authorized (never logged out).
    phone.handle_relay_event(published_event);
    assert_eq!(
        phone.logged_in.as_ref().unwrap().authorization_state,
        LocalAuthorizationState::Authorized,
        "phone must stay authorized after desktop registers"
    );
    assert!(
        phone.app_keys[&owner.public_key().to_hex()]
            .devices
            .iter()
            .any(|d| d.identity_pubkey_hex == desktop_device.public_key().to_hex()),
        "phone must learn about the newly registered desktop device"
    );
}

#[test]
fn restore_projection_and_catch_up_replay_app_keys_newest_first_without_false_revocation() {
    let owner = Keys::generate();
    let old_device = Keys::generate();
    let phone_device = Keys::generate();
    let now = unix_now().get();

    // Generate E_old (without phone_device) and E_new (with phone_device) such
    // that E_old.id < E_new.id lexicographically, reproducing hash-order replay.
    let (stale_event, current_event) = loop {
        let stale = AppKeys::new(vec![DeviceEntry::new(old_device.public_key(), now - 200)])
            .get_event_at(owner.public_key(), now - 100)
            .sign_with_keys(&owner)
            .unwrap();
        let current = AppKeys::new(vec![
            DeviceEntry::new(old_device.public_key(), now - 200),
            DeviceEntry::new(phone_device.public_key(), now - 50),
        ])
        .get_event_at(owner.public_key(), now - 20)
        .sign_with_keys(&owner)
        .unwrap();
        if stale.id.to_hex() < current.id.to_hex() {
            break (stale, current);
        }
    };

    // Sub-case A: DeviceSyncRecord::Authorization projection replay order.
    let temp = tempfile::TempDir::new().unwrap();
    let mut phone = AppCore::new(
        flume::unbounded().0,
        flume::unbounded().0,
        temp.path().to_string_lossy().to_string(),
        Arc::new(RwLock::new(AppState::empty())),
    );
    phone
        .start_primary_session(owner.clone(), phone_device.clone(), false, false)
        .unwrap();
    phone.capture_authorization_event(&stale_event).unwrap();
    phone.capture_authorization_event(&current_event).unwrap();
    // Simulate a clean protocol engine on restart before evidence is cached.
    phone.app_keys.remove(&owner.public_key().to_hex());
    let fresh_storage = Arc::new(InMemoryStorage::new()) as Arc<dyn StorageAdapter>;
    install_test_protocol_engine(
        &mut phone,
        &owner,
        &phone_device,
        fresh_storage,
        None,
        None,
    );
    phone.restore_device_sync_record_projection().unwrap();
    assert_eq!(
        phone.logged_in.as_ref().unwrap().authorization_state,
        LocalAuthorizationState::Authorized,
        "hash-ordered authorization record replay must not falsely latch Revoked"
    );

    // Sub-case B: FetchCatchUpEvents chunked delivery with E_old before E_new.
    let mut catchup_phone = logged_in_test_core("catchup-order-phone", &owner, &phone_device);
    catchup_phone.app_keys.remove(&owner.public_key().to_hex());
    let fresh_storage = Arc::new(InMemoryStorage::new()) as Arc<dyn StorageAdapter>;
    install_test_protocol_engine(
        &mut catchup_phone,
        &owner,
        &phone_device,
        fresh_storage,
        None,
        None,
    );
    let mut batch = vec![stale_event.clone()];
    for i in 0..70 {
        batch.push(
            EventBuilder::new(Kind::Metadata, format!("{{\"name\":\"peer-{i}\"}}"))
                .sign_with_keys(&Keys::generate())
                .unwrap(),
        );
    }
    batch.push(current_event.clone());
    catchup_phone.handle_internal(InternalEvent::FetchCatchUpEvents(batch));
    assert_eq!(
        catchup_phone.logged_in.as_ref().unwrap().authorization_state,
        LocalAuthorizationState::Authorized,
        "chunked catch-up containing stale + current AppKeys must not revoke phone"
    );

    // Sub-case C: Re-login with a brand new device key on a DB whose prior device
    // was Revoked must NOT inherit Revoked onto the new device key.
    let new_device = Keys::generate();
    phone.logged_in.as_mut().unwrap().authorization_state = LocalAuthorizationState::Revoked;
    phone.persist_best_effort_inner();
    phone
        .start_primary_session(owner.clone(), new_device, true, false)
        .unwrap();
    assert_eq!(
        phone.logged_in.as_ref().unwrap().authorization_state,
        LocalAuthorizationState::Authorized,
        "a fresh device key must not inherit a previous device's Revoked status"
    );
}

#[test]
fn deferred_registration_recovery_retries_when_additional_relay_connects() {
    let owner = Keys::generate();
    let device = Keys::generate();
    let temp = tempfile::TempDir::new().unwrap();
    let mut core = AppCore::new(
        flume::unbounded().0,
        flume::unbounded().0,
        temp.path().to_string_lossy().to_string(),
        Arc::new(RwLock::new(AppState::empty())),
    );
    core.preferences.nostr_relay_urls = vec![
        "ws://127.0.0.1:49001".to_string(),
        "ws://127.0.0.1:49002".to_string(),
    ];
    core.start_primary_session(owner.clone(), device.clone(), true, false)
        .unwrap();
    assert!(core.defer_owner_app_keys_publish);
    let gen = core.relay_status.watch_generation;

    // First relay connects, lookup finishes with 1/2 -> remains pending.
    core.handle_relay_status_changed_for_generation(
        "ws://127.0.0.1:49001".to_string(),
        RelayStatus::Connected,
        gen,
    );
    core.complete_owner_registration_lookup(gen, owner.public_key(), device.public_key(), 1, 1, vec![]);
    assert!(core.defer_owner_app_keys_publish);
    assert_eq!(core.owner_registration_lookup_generation, None);

    // Second relay connects -> must trigger deferred owner registration recovery again.
    core.handle_relay_status_changed_for_generation(
        "ws://127.0.0.1:49002".to_string(),
        RelayStatus::Connected,
        gen,
    );
    assert_eq!(
        core.owner_registration_lookup_generation,
        Some(gen),
        "connecting an additional relay must re-trigger pending owner registration lookup"
    );
}
