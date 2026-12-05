use super::*;

#[test]
fn nearby_snapshot_excludes_self_before_and_after_device_list_arrives() {
    let directory = tempfile::TempDir::new().unwrap();
    let (updates_tx, updates_rx) = flume::unbounded();
    let mut core = AppCore::new(
        updates_tx,
        flume::unbounded().0,
        directory.path().to_string_lossy().to_string(),
        Arc::new(RwLock::new(AppState::empty())),
    );
    core.create_account("Me");
    let login = core.logged_in.as_ref().unwrap();
    let owner = login.owner_keys.as_ref().unwrap().clone();
    let local_device = login.device_keys.public_key();
    let sibling_device = Keys::generate().public_key();
    let other_device = Keys::generate().public_key().to_hex();
    let sibling_id = sibling_device.to_hex().to_ascii_uppercase();
    // A restored account can discover links before its device list arrives.
    core.app_keys.remove(&owner.public_key().to_hex());
    let latest_snapshot = || {
        updates_rx
            .try_iter()
            .filter_map(|update| match update {
                AppUpdate::NearbyPeersChanged {
                    snapshot,
                    bluetooth_peer_ids,
                    lan_peer_ids,
                } => Some((snapshot, bluetooth_peer_ids, lan_peer_ids)),
                _ => None,
            })
            .last()
            .expect("nearby snapshot")
    };
    let link = |id: String, transport: &str| crate::updates::FipsNearbyLinkSnapshot {
        device_pubkey_hex: id,
        transport_type: transport.to_string(),
        transport_addr: Some("192.168.1.25:7000".to_string()),
    };
    core.handle_internal(InternalEvent::FipsNearbyPeersChanged {
        generation: core.fips_connection_generation,
        peers: vec![
            link(local_device.to_hex().to_ascii_uppercase(), "BLE"),
            link(sibling_id.clone(), "UDP"),
            link(other_device.clone(), "Bluetooth"),
        ],
    });
    let (snapshot, bluetooth, lan) = latest_snapshot();
    assert_eq!(
        snapshot
            .peers
            .iter()
            .map(|peer| &peer.id)
            .collect::<Vec<_>>(),
        vec![&sibling_id, &other_device],
        "the current device must be hidden even before its device list arrives"
    );
    assert_eq!(bluetooth, vec![other_device.clone()]);
    assert_eq!(lan, vec![sibling_id]);

    let created_at = unix_now().get().saturating_add(1);
    let device_list = AppKeys::new(vec![
        DeviceEntry::new(local_device, created_at),
        DeviceEntry::new(sibling_device, created_at),
    ])
    .get_event_at(owner.public_key(), created_at)
    .sign_with_keys(&owner)
    .unwrap();
    let previous_generation = core.fips_connection_generation;
    let links = core.fips_nearby_links.clone();
    core.handle_relay_event(device_list);
    reconnect_fixture_after_runtime_change(&mut core, previous_generation, links);
    let (snapshot, bluetooth, lan) = latest_snapshot();
    assert_eq!(snapshot.peers.len(), 1);
    assert_eq!(snapshot.peers[0].id, other_device);
    assert_eq!(bluetooth, vec![other_device]);
    assert!(lan.is_empty(), "linked devices are not other nearby users");
    assert_eq!(
        core.fips_nearby_links.len(),
        3,
        "keep links for device sync"
    );
    assert!(core.app_keys[&owner.public_key().to_hex()]
        .devices
        .iter()
        .any(|device| device.identity_pubkey_hex == sibling_device.to_hex()));
}

#[test]
fn nearby_snapshot_excludes_transit_connections() {
    let directory = tempfile::TempDir::new().unwrap();
    let (updates_tx, updates_rx) = flume::unbounded();
    let mut core = AppCore::new(
        updates_tx,
        flume::unbounded().0,
        directory.path().to_string_lossy().to_string(),
        Arc::new(RwLock::new(AppState::empty())),
    );
    let link = |id: &str, transport: &str| crate::updates::FipsNearbyLinkSnapshot {
        device_pubkey_hex: id.repeat(32),
        transport_type: transport.to_string(),
        transport_addr: Some("192.168.1.25:7000".to_string()),
    };

    for links in [
        vec![link("01", "websocket"), link("02", "WebSocket")],
        vec![
            link("01", "websocket"),
            link("02", "WebSocket"),
            link("03", "BLE"),
            link("04", "udp"),
            link("05", "Ethernet"),
            link("06", "Bluetooth"),
            link("07", "webrtc"),
            link("08", ""),
        ],
    ] {
        let has_local_peers = links.len() > 2;
        while updates_rx.try_recv().is_ok() {}
        core.handle_internal(InternalEvent::FipsNearbyPeersChanged {
            generation: core.fips_connection_generation,
            peers: links,
        });
        let (snapshot, bluetooth_peer_ids, lan_peer_ids) = updates_rx
            .try_iter()
            .find_map(|update| match update {
                AppUpdate::NearbyPeersChanged {
                    snapshot,
                    bluetooth_peer_ids,
                    lan_peer_ids,
                } => Some((snapshot, bluetooth_peer_ids, lan_peer_ids)),
                _ => None,
            })
            .expect("nearby snapshot");

        let expected_ids = if has_local_peers {
            vec![
                "03".repeat(32),
                "04".repeat(32),
                "05".repeat(32),
                "06".repeat(32),
            ]
        } else {
            Vec::new()
        };
        assert_eq!(
            snapshot
                .peers
                .iter()
                .map(|peer| peer.id.clone())
                .collect::<Vec<_>>(),
            expected_ids,
            "the chat-list preview must contain only Bluetooth and LAN peers"
        );
        assert_eq!(
            bluetooth_peer_ids,
            if has_local_peers {
                vec!["03".repeat(32), "06".repeat(32)]
            } else {
                Vec::new()
            }
        );
        assert_eq!(
            lan_peer_ids,
            if has_local_peers {
                vec!["04".repeat(32), "05".repeat(32)]
            } else {
                Vec::new()
            }
        );
    }
}

#[test]
fn nearby_snapshot_does_not_treat_internet_udp_contacts_as_local() {
    let directory = tempfile::TempDir::new().unwrap();
    let (tx, rx) = flume::unbounded();
    let mut core = AppCore::new(
        tx,
        flume::unbounded().0,
        directory.path().to_string_lossy().into_owned(),
        Arc::new(RwLock::new(AppState::empty())),
    );
    let addresses = [
        Some("8.8.8.8:7000"),
        Some("[2606:4700:4700::1111]:7000"),
        None,
        Some("unrecognized"),
        Some("127.0.0.1:7000"),
        Some("192.168.1.25:7000"),
        Some("[fe80::abcd%4]:7000"),
    ];
    core.fips_nearby_links = addresses
        .iter()
        .enumerate()
        .map(|(index, addr)| crate::updates::FipsNearbyLinkSnapshot {
            device_pubkey_hex: format!("{index:064x}"),
            transport_type: "UDP".to_string(),
            transport_addr: addr.map(str::to_string),
        })
        .collect();
    core.emit_fips_nearby_peers();
    let ids = rx
        .try_iter()
        .find_map(|update| match update {
            AppUpdate::NearbyPeersChanged { lan_peer_ids, .. } => Some(lan_peer_ids),
            _ => None,
        })
        .unwrap();
    assert_eq!(ids, vec![format!("{:064x}", 5), format!("{:064x}", 6)]);
}

#[test]
fn bluetooth_dropouts_have_a_display_only_grace_period() {
    let directory = tempfile::TempDir::new().unwrap();
    let (tx, rx) = flume::unbounded();
    let mut core = AppCore::new(
        tx,
        flume::unbounded().0,
        directory.path().to_string_lossy().into_owned(),
        Arc::new(RwLock::new(AppState::empty())),
    );
    core.preferences.nearby_enabled = true;
    core.preferences.nearby_bluetooth_enabled = true;
    let id = "ab".repeat(32);
    let ble = crate::updates::FipsNearbyLinkSnapshot {
        device_pubkey_hex: id.clone(),
        transport_type: "BLE".to_owned(),
        transport_addr: None,
    };
    let snapshot = || {
        rx.try_iter()
            .filter_map(|update| match update {
                AppUpdate::NearbyPeersChanged {
                    snapshot,
                    bluetooth_peer_ids,
                    ..
                } => Some((snapshot.peers, bluetooth_peer_ids)),
                _ => None,
            })
            .last()
            .unwrap()
    };

    core.update_fips_connection_links(vec![ble.clone()]);
    core.update_fips_connection_links(vec![]);
    let (rows, bluetooth) = snapshot();
    assert_eq!(bluetooth.as_slice(), std::slice::from_ref(&id));
    assert_eq!(rows.len(), 1);
    assert!(core.fips_nearby_links.is_empty());
    let ble_key = (id.clone(), true);
    let first_deadline = core.recent_nearby_peers[&ble_key].expires;
    core.expire_recent_nearby_peers(first_deadline - Duration::from_millis(1));
    assert!(core.recent_nearby_peers.contains_key(&ble_key));

    core.update_fips_connection_links(vec![ble.clone()]);
    assert_eq!(
        snapshot().0.len(),
        1,
        "reconnecting must not duplicate the row"
    );
    assert!(core.recent_nearby_peers.is_empty());
    core.update_fips_connection_links(vec![]);
    core.expire_recent_nearby_peers(first_deadline);
    assert!(
        core.recent_nearby_peers.contains_key(&ble_key),
        "an old timer must respect the new deadline"
    );
    core.expire_recent_nearby_peers(core.recent_nearby_peers[&ble_key].expires);
    assert!(snapshot().0.is_empty());

    core.update_fips_connection_links(vec![ble.clone()]);
    core.update_fips_connection_links(vec![crate::updates::FipsNearbyLinkSnapshot {
        transport_type: "UDP".to_owned(),
        transport_addr: Some("192.168.1.2:7370".to_owned()),
        ..ble.clone()
    }]);
    let (rows, bluetooth) = snapshot();
    assert_eq!(rows.len(), 1);
    assert!(
        bluetooth.is_empty(),
        "live LAN already accounts for this peer"
    );
    core.update_fips_connection_links(vec![]);
    assert_eq!(
        snapshot().1,
        [id],
        "a brief LAN handover must not erase the Bluetooth sighting"
    );
    core.set_nearby_bluetooth_enabled(false);
    assert!(
        snapshot().0.is_empty(),
        "turning Bluetooth off ends the grace period"
    );
    core.set_nearby_bluetooth_enabled(true);
    core.update_fips_connection_links(vec![ble]);
    core.update_fips_connection_links(vec![]);
    core.stop_device_sync();
    assert!(
        snapshot().0.is_empty(),
        "stopping the runtime must clear remembered peers"
    );
}

#[test]
fn lan_peers_stay_listed_through_brief_link_loss_and_then_expire() {
    let directory = tempfile::TempDir::new().unwrap();
    let (tx, rx) = flume::unbounded();
    let mut core = AppCore::new(
        tx,
        flume::unbounded().0,
        directory.path().to_string_lossy().into_owned(),
        Arc::new(RwLock::new(AppState::empty())),
    );
    core.preferences.nearby_enabled = true;
    core.preferences.nearby_lan_enabled = true;
    let id = "cd".repeat(32);
    let lan = crate::updates::FipsNearbyLinkSnapshot {
        device_pubkey_hex: id.clone(),
        transport_type: "udp".to_owned(),
        transport_addr: Some("192.168.178.20:52296".to_owned()),
    };
    let lan_rows = || {
        rx.try_iter()
            .filter_map(|update| match update {
                AppUpdate::NearbyPeersChanged {
                    snapshot,
                    lan_peer_ids,
                    ..
                } => Some((snapshot.peers.len(), lan_peer_ids)),
                _ => None,
            })
            .last()
            .unwrap()
    };

    core.update_fips_connection_links(vec![lan.clone()]);
    assert_eq!(lan_rows(), (1, vec![id.clone()]));
    // A missed heartbeat window or a timed-out peer snapshot reports no links.
    core.update_fips_connection_links(vec![]);
    assert_eq!(
        lan_rows(),
        (1, vec![id.clone()]),
        "brief loss keeps the row"
    );
    assert!(
        core.fips_nearby_links.is_empty(),
        "transport state stays exact"
    );
    let lan_key = (id.clone(), false);
    let deadline = core.recent_nearby_peers[&lan_key].expires;
    assert!(deadline <= Instant::now() + super::NEARBY_PRESENCE_HOLD);

    // FIPS can re-path a same-LAN peer through the router's public address.
    core.update_fips_connection_links(vec![crate::updates::FipsNearbyLinkSnapshot {
        transport_addr: Some("203.0.113.7:41000".to_owned()),
        ..lan.clone()
    }]);
    assert_eq!(lan_rows(), (1, vec![id.clone()]), "re-path keeps the row");

    core.update_fips_connection_links(vec![lan.clone()]);
    assert_eq!(
        lan_rows(),
        (1, vec![id.clone()]),
        "reconnect does not duplicate"
    );
    assert!(core.recent_nearby_peers.is_empty());

    core.update_fips_connection_links(vec![]);
    let deadline = core.recent_nearby_peers[&lan_key].expires;
    core.expire_recent_nearby_peers(deadline - Duration::from_millis(1));
    assert!(core.recent_nearby_peers.contains_key(&lan_key));
    core.expire_recent_nearby_peers(deadline);
    assert_eq!(
        lan_rows(),
        (0, vec![]),
        "an unreachable peer leaves after the hold"
    );

    core.update_fips_connection_links(vec![lan]);
    core.update_fips_connection_links(vec![]);
    core.set_nearby_lan_enabled(false);
    assert_eq!(lan_rows(), (0, vec![]), "turning LAN off ends the hold");
}

#[test]
fn bluetooth_and_lan_holds_stay_independent_for_the_same_device() {
    let directory = tempfile::TempDir::new().unwrap();
    let (tx, rx) = flume::unbounded();
    let mut core = AppCore::new(
        tx,
        flume::unbounded().0,
        directory.path().to_string_lossy().into_owned(),
        Arc::new(RwLock::new(AppState::empty())),
    );
    core.preferences.nearby_enabled = true;
    core.preferences.nearby_bluetooth_enabled = true;
    core.preferences.nearby_lan_enabled = true;
    let id = "ef".repeat(32);
    let ble = crate::updates::FipsNearbyLinkSnapshot {
        device_pubkey_hex: id.clone(),
        transport_type: "BLE".to_owned(),
        transport_addr: None,
    };
    let lan = crate::updates::FipsNearbyLinkSnapshot {
        device_pubkey_hex: id.clone(),
        transport_type: "udp".to_owned(),
        transport_addr: Some("192.168.1.42:7370".to_owned()),
    };

    core.update_fips_connection_links(vec![ble]);
    core.update_fips_connection_links(vec![lan]);
    core.update_fips_connection_links(vec![]);
    let (snapshot, bluetooth, lan_ids) = rx
        .try_iter()
        .filter_map(|update| match update {
            AppUpdate::NearbyPeersChanged {
                snapshot,
                bluetooth_peer_ids,
                lan_peer_ids,
            } => Some((snapshot, bluetooth_peer_ids, lan_peer_ids)),
            _ => None,
        })
        .last()
        .unwrap();
    assert_eq!(
        snapshot.peers.len(),
        1,
        "peer held on both transports must not duplicate in the peer list"
    );
    assert_eq!(bluetooth, vec![id.clone()]);
    assert_eq!(lan_ids, vec![id]);
}

#[test]
fn native_lan_sighting_keeps_repathed_authenticated_peer_nearby_without_showing_unauthenticated_adverts(
) {
    let directory = tempfile::TempDir::new().unwrap();
    let (tx, rx) = flume::unbounded();
    let mut core = AppCore::new(
        tx,
        flume::unbounded().0,
        directory.path().to_string_lossy().into_owned(),
        Arc::new(RwLock::new(AppState::empty())),
    );
    core.create_account("Local");
    core.preferences.nearby_enabled = true;
    core.preferences.nearby_lan_enabled = true;
    let peer_keys = Keys::generate();
    let peer_hex = peer_keys.public_key().to_hex();
    let peer_npub = peer_keys.public_key().to_bech32().unwrap();

    // Unauthenticated mDNS sighting alone must never surface a peer in Nearby.
    core.report_nearby_lan_peer(
        &peer_npub,
        vec![
            "127.0.0.1:7370".to_string(),
            "8.8.8.8:7370".to_string(),
            "192.168.1.88:54321".to_string(),
        ],
    );
    {
        let peers = core.native_lan_peers.read().unwrap();
        let entry = peers.get(&peer_hex).expect("valid local LAN hint stored");
        assert_eq!(
            entry.addresses,
            vec!["192.168.1.88:54321"
                .parse::<std::net::SocketAddr>()
                .unwrap()],
            "loopback and public internet addresses must be stripped"
        );
    }
    assert!(
        core.build_nearby_snapshot().0.peers.is_empty(),
        "unauthenticated LAN hints must not appear before FIPS Noise handshake"
    );

    // Once FIPS authenticates the peer, even if FIPS re-paths it over WebRTC or
    // router hairpin NAT, the active local LAN sighting keeps it online in Nearby.
    core.update_fips_connection_links(vec![crate::updates::FipsNearbyLinkSnapshot {
        device_pubkey_hex: peer_hex.clone(),
        transport_type: "webrtc".to_owned(),
        transport_addr: Some("203.0.113.10:41234".to_owned()),
    }]);
    let (snapshot, _, lan_ids) = core.build_nearby_snapshot();
    assert_eq!(lan_ids, vec![peer_hex.clone()]);
    assert_eq!(snapshot.peers.len(), 1);

    // When the peer leaves the local LAN, it enters the grace hold and no longer
    // counts as a live local link.
    core.remove_nearby_lan_peer(&peer_npub);
    assert!(!core.is_local_nearby_link(&core.fips_nearby_links[0]));
    let _ = rx;
}

#[test]
fn native_lan_advertisement_exposes_only_device_npub_and_clears_when_disabled() {
    let directory = tempfile::TempDir::new().unwrap();
    let (tx, rx) = flume::unbounded();
    let mut core = AppCore::new(
        tx,
        flume::unbounded().0,
        directory.path().to_string_lossy().into_owned(),
        Arc::new(RwLock::new(AppState::empty())),
    );
    let owner_keys = Keys::generate();
    let device_keys = Keys::generate();
    assert_ne!(owner_keys.public_key(), device_keys.public_key());
    let owner_hex = owner_keys.public_key().to_hex();
    let owner_npub = owner_keys.public_key().to_bech32().unwrap();
    let device_npub = device_keys.public_key().to_bech32().unwrap();
    core.handle_action(AppAction::RestoreAccountBundle {
        owner_nsec: None,
        owner_pubkey_hex: owner_hex.clone(),
        device_nsec: device_keys.secret_key().to_bech32().unwrap(),
    });
    core.set_native_lan_discovery_active(true);
    core.set_nearby_enabled(true);
    core.set_nearby_lan_enabled(true);
    let advert = core
        .current_nearby_lan_advertisement()
        .expect("native LAN advertisement published when enabled");
    assert_eq!(advert.npub, device_npub);
    assert_ne!(
        advert.npub, owner_npub,
        "LAN advert must carry only device identity, never account owner pubkey"
    );
    assert_eq!(advert.scope, super::FIPS_NEARBY_SCOPE);
    assert_ne!(advert.udp_port, 0);
    assert_eq!(advert.protocol_version, 1);

    #[cfg(target_os = "macos")]
    {
        let txt = crate::macos_lan::encode_txt_record(&advert);
        let parsed = crate::macos_lan::parse_txt_record(&txt);
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed.get("npub"), Some(&device_npub));
        assert_eq!(
            parsed.get("scope").map(String::as_str),
            Some(super::FIPS_NEARBY_SCOPE)
        );
        assert_eq!(parsed.get("v").map(String::as_str), Some("1"));
        let txt_str = String::from_utf8_lossy(&txt);
        assert!(!txt_str.contains(&owner_hex));
        assert!(!txt_str.contains(&owner_npub));
    }

    // Disabling LAN immediately clears the advertisement and emits None.
    while rx.try_recv().is_ok() {}
    core.set_nearby_lan_enabled(false);
    assert!(core.current_nearby_lan_advertisement().is_none());
    let cleared = rx.try_iter().any(|update| {
        matches!(
            update,
            AppUpdate::NearbyLanAdvertisementChanged {
                advertisement: None
            }
        )
    });
    assert!(
        cleared,
        "turning LAN off must notify native DNS-SD to stop advertising"
    );
}
