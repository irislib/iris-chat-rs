use super::*;

#[test]
fn same_host_files_are_enabled_unless_explicitly_disabled() {
    assert!(same_host_hashtree_setting(None));
    for value in ["", "1", "true", "YES", " on "] {
        assert!(same_host_hashtree_setting(Some(value)));
    }
    for value in ["0", "false", "NO", " off "] {
        assert!(!same_host_hashtree_setting(Some(value)));
    }
}

#[test]
fn websocket_seeds_default_to_osiris_then_lnvps() {
    assert_eq!(
        websocket_seed_urls(None),
        vec![
            "wss://fips2.iris.to/fips".to_string(),
            "wss://fips1.iris.to/fips".to_string(),
        ]
    );
}

#[test]
fn websocket_seed_override_can_replace_or_disable_defaults() {
    assert_eq!(
        websocket_seed_urls(Some(" wss://one.example/fips, wss://two.example/fips ")),
        vec![
            "wss://one.example/fips".to_string(),
            "wss://two.example/fips".to_string(),
        ]
    );
    assert!(websocket_seed_urls(Some("  ")).is_empty());
}

#[test]
fn local_rendezvous_override_requires_nonzero_ipv4_loopback() {
    assert_eq!(
        parse_local_rendezvous_addr("127.0.0.1:32112").unwrap(),
        "127.0.0.1:32112".parse::<SocketAddrV4>().unwrap()
    );
    assert!(parse_local_rendezvous_addr("0.0.0.0:32112").is_err());
    assert!(parse_local_rendezvous_addr("127.0.0.1:0").is_err());
    assert!(parse_local_rendezvous_addr("[::1]:32112").is_err());
}

#[test]
fn fips_lan_uses_scoped_bidirectional_ephemeral_udp() {
    let mut config = Config::new();
    configure_fips_lan(&mut config, true, true);

    assert!(config.node.discovery.lan.enabled);
    let TransportInstances::Single(udp) = config.transports.udp else {
        panic!("expected one UDP transport");
    };
    assert_eq!(udp.bind_addr.as_deref(), Some("0.0.0.0:0"));
    assert_eq!(udp.advertise_on_nostr, Some(false));
    assert_eq!(udp.public, Some(false));
    assert_eq!(udp.outbound_only, Some(false));
    assert_eq!(udp.accept_connections, Some(true));
}

#[test]
fn disabling_fips_lan_removes_udp_transport() {
    let mut config = Config::new();
    configure_fips_lan(&mut config, true, true);
    configure_fips_lan(&mut config, false, false);

    assert!(!config.node.discovery.lan.enabled);
    assert!(config.transports.udp.is_empty());
}

#[test]
fn fips_lan_can_start_before_any_remote_peer_is_known() {
    let temp_dir = tempfile::TempDir::new().unwrap();
    let mut core = AppCore::new(
        flume::unbounded().0,
        flume::unbounded().0,
        temp_dir.path().to_string_lossy().to_string(),
        Arc::new(RwLock::new(AppState::empty())),
    );
    core.create_account("LAN discovery");
    core.preferences.nearby_enabled = true;
    core.preferences.nearby_lan_enabled = true;

    let config = core.device_sync_config().expect("nearby-only config");

    assert!(config.peers.is_empty());
    assert!(config.nearby_ip_enabled);
}

#[test]
fn relay_free_non_nearby_webrtc_caps_connections_and_disables_nostr_and_stun() {
    let mut config = fips_client_config();
    let publish_adverts =
        configure_fips_webrtc_and_nostr(&mut config, true, &[], false, "iris-chat-device-sync");

    assert!(!publish_adverts);
    assert!(!config.node.discovery.nostr.enabled);
    assert!(!config.node.discovery.nostr.advertise);
    assert!(config.node.discovery.nostr.advert_relays.is_empty());
    assert!(config.node.discovery.nostr.stun_servers.is_empty());
    let TransportInstances::Single(webrtc) = &config.transports.webrtc else {
        panic!("expected one WebRTC transport");
    };
    assert_eq!(webrtc.max_connections, Some(FIPS_WEBRTC_MAX_CONNECTIONS));
    assert_eq!(webrtc.max_connections(), 8);
    assert_eq!(webrtc.advertise_on_nostr, Some(false));
    assert_eq!(webrtc.auto_connect, Some(true));
    assert_eq!(webrtc.accept_connections, Some(true));
    assert_eq!(webrtc.stun_servers, Some(Vec::new()));
    assert!(webrtc
        .stun_servers(&config.node.discovery.nostr.stun_servers)
        .is_empty());
    config
        .validate()
        .expect("relay-free WebRTC config validates");
}

#[test]
fn relay_or_nearby_webrtc_caps_connections_and_enables_external_nostr_discovery() {
    let relays = vec!["wss://relay.example".to_string()];
    let mut with_relays = fips_client_config();
    let publish_with_relays = configure_fips_webrtc_and_nostr(
        &mut with_relays,
        true,
        &relays,
        false,
        "iris-chat-device-sync",
    );

    assert!(publish_with_relays);
    assert!(with_relays.node.discovery.nostr.enabled);
    assert!(with_relays.node.discovery.nostr.advertise);
    assert_eq!(
        with_relays.node.discovery.nostr.peerfinding_source,
        NostrPeerfindingSource::External
    );
    assert_eq!(
        with_relays.node.discovery.nostr.policy,
        NostrDiscoveryPolicy::ConfiguredOnly
    );
    assert_eq!(with_relays.node.discovery.nostr.advert_relays, relays);
    assert!(!with_relays.node.discovery.nostr.stun_servers.is_empty());
    let TransportInstances::Single(webrtc) = &with_relays.transports.webrtc else {
        panic!("expected one WebRTC transport");
    };
    assert_eq!(webrtc.max_connections, Some(8));
    assert_eq!(webrtc.advertise_on_nostr, Some(true));
    assert_eq!(webrtc.auto_connect, Some(true));
    assert_eq!(webrtc.accept_connections, Some(true));
    assert!(webrtc.stun_servers.is_none());
    with_relays
        .validate()
        .expect("relay-backed WebRTC config validates");

    let mut nearby = fips_client_config();
    let publish_nearby = configure_fips_webrtc_and_nostr(
        &mut nearby,
        true,
        &[],
        true,
        super::super::super::fips_nearby::FIPS_NEARBY_SCOPE,
    );
    assert!(publish_nearby);
    assert!(nearby.node.discovery.nostr.enabled);
    assert_eq!(
        nearby.node.discovery.nostr.policy,
        NostrDiscoveryPolicy::Open
    );
    let TransportInstances::Single(nearby_webrtc) = &nearby.transports.webrtc else {
        panic!("expected one WebRTC transport");
    };
    assert_eq!(nearby_webrtc.max_connections, Some(8));
    nearby.validate().expect("nearby WebRTC config validates");

    let mut disabled = fips_client_config();
    let publish_disabled =
        configure_fips_webrtc_and_nostr(&mut disabled, false, &relays, true, "iris-chat");
    assert!(!publish_disabled);
    assert!(!disabled.node.discovery.nostr.enabled);
    assert!(!disabled.node.discovery.nostr.advertise);
    assert!(disabled.node.discovery.nostr.advert_relays.is_empty());
    assert!(disabled.node.discovery.nostr.stun_servers.is_empty());
    assert!(disabled.transports.webrtc.is_empty());
    disabled
        .validate()
        .expect("disabled WebRTC config validates");
}
