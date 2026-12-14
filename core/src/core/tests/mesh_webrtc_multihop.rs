use super::*;
use fips_core::config::{
    PeerAddress, PeerConfig, RoutingMode, TransportInstances, WebRtcConfig, WebSocketConfig,
};
use fips_core::{Config as FipsConfig, FipsEndpoint, PeerIdentity};
use nostr_pubsub::{EventBus, EventSource, VerifiedEvent};

fn webrtc_peer_config(npub: &str) -> PeerConfig {
    let identity = PeerIdentity::from_npub(npub).expect("valid peer npub");
    let pubkey_hex = identity
        .pubkey_full()
        .serialize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    PeerConfig {
        npub: npub.to_string(),
        addresses: vec![PeerAddress::new("webrtc", pubkey_hex)],
        ..PeerConfig::default()
    }
}

async fn start_ws_bootstrap_seed(scope: &str) -> (Arc<FipsEndpoint>, String) {
    let keys = Keys::generate();
    let addr = reserve_tcp_addr();
    let mut config = FipsConfig::new();
    config.node.routing.mode = RoutingMode::ReplyLearned;
    config.node.control.enabled = false;
    config.node.discovery.lan.enabled = false;
    config.node.discovery.local.enabled = false;
    config.node.discovery.nostr.enabled = false;
    config.node.discovery.nostr.advertise = false;
    config.node.discovery.nostr.advert_relays.clear();
    config.node.discovery.nostr.stun_servers.clear();
    config.transports.websocket = TransportInstances::Single(WebSocketConfig {
        bind_addr: Some(addr.to_string()),
        path: Some("/fips".to_string()),
        ..WebSocketConfig::default()
    });
    let endpoint = Arc::new(
        FipsEndpoint::builder()
            .config(config)
            .identity_nsec(keys.secret_key().to_secret_hex())
            .discovery_scope(scope)
            .without_system_tun()
            .bind()
            .await
            .expect("bind WS bootstrap seed"),
    );
    (endpoint, format!("ws://{addr}/fips"))
}

async fn start_webrtc_transit(scope: &str, seed_urls: Vec<String>) -> Arc<FipsEndpoint> {
    let keys = Keys::generate();
    let mut config = FipsConfig::new();
    config.node.routing.mode = RoutingMode::ReplyLearned;
    config.node.control.enabled = false;
    config.node.discovery.lan.enabled = false;
    config.node.discovery.local.enabled = false;
    config.node.discovery.nostr.enabled = false;
    config.node.discovery.nostr.advertise = false;
    config.node.discovery.nostr.advert_relays.clear();
    config.node.discovery.nostr.stun_servers.clear();
    config.node.retry.base_interval_secs = 1;
    config.node.retry.max_backoff_secs = 2;
    config.transports.websocket = TransportInstances::Single(WebSocketConfig {
        seed_urls,
        ..WebSocketConfig::default()
    });
    config.transports.webrtc = TransportInstances::Single(WebRtcConfig {
        advertise_on_nostr: Some(false),
        auto_connect: Some(true),
        accept_connections: Some(true),
        max_connections: Some(8),
        ice_gather_timeout_ms: Some(1_500),
        stun_servers: Some(Vec::new()),
        ..WebRtcConfig::default()
    });
    Arc::new(
        FipsEndpoint::builder()
            .config(config)
            .identity_nsec(keys.secret_key().to_secret_hex())
            .discovery_scope(scope)
            .without_system_tun()
            .bind()
            .await
            .expect("bind WebRTC transit"),
    )
}

async fn wait_for_transport_peer(
    endpoint: &FipsEndpoint,
    target_npub: &str,
    transport_type: &str,
    timeout: Duration,
) {
    let waited = tokio::time::timeout(timeout, async {
        loop {
            if let Ok(peers) = endpoint.peers().await {
                if peers.iter().any(|peer| {
                    peer.npub == target_npub
                        && peer.connected
                        && peer.transport_type.as_deref() == Some(transport_type)
                }) {
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await;
    if waited.is_err() {
        let peers = endpoint.peers().await.unwrap_or_default();
        panic!(
            "timed out waiting for {transport_type} link to {target_npub}; peers={:?}",
            peers
                .iter()
                .map(|peer| (
                    &peer.npub,
                    peer.connected,
                    &peer.transport_type,
                    &peer.transport_addr
                ))
                .collect::<Vec<_>>()
        );
    }
}

async fn connected_peer_transports(endpoint: &FipsEndpoint) -> Vec<(String, Option<String>)> {
    let mut peers = endpoint
        .peers()
        .await
        .expect("endpoint peers")
        .into_iter()
        .filter(|peer| peer.connected)
        .map(|peer| (peer.npub, peer.transport_type))
        .collect::<Vec<_>>();
    peers.sort();
    peers
}

#[test]
fn device_sync_and_pubsub_cross_2hop_webrtc_without_relays_stun_or_live_ws_seeds() {
    let owner = Keys::generate();
    let alice = test_keys_with_compressed_prefix(0x03);
    let bob = test_keys_with_compressed_prefix(0x02);
    let (mut alice_core, _, _alice_dir) =
        logged_in_test_core_with_updates("webrtc-2hop-alice", &owner, &alice);
    let (mut bob_core, _, _bob_dir) =
        logged_in_test_core_with_updates("webrtc-2hop-bob", &owner, &bob);

    let (alice_tx, alice_rx) = flume::unbounded();
    alice_core.core_sender = alice_tx.clone();
    alice_core.priority_sender = alice_tx;
    let (bob_tx, bob_rx) = flume::unbounded();
    bob_core.core_sender = bob_tx.clone();
    bob_core.priority_sender = bob_tx;

    configure_test_device_sync_profile(&mut alice_core, &owner, &alice, &bob, None);
    configure_test_device_sync_profile(&mut bob_core, &owner, &bob, &alice, None);

    let runtime = tokio::runtime::Runtime::new().unwrap();
    let scope = format!("chat-webrtc-2hop-{}", uuid::Uuid::new_v4());
    let (seed_ab, seed_ab_url) = runtime.block_on(start_ws_bootstrap_seed(&scope));
    let (seed_bc, seed_bc_url) = runtime.block_on(start_ws_bootstrap_seed(&scope));
    let transit = runtime.block_on(start_webrtc_transit(
        &scope,
        vec![seed_ab_url.clone(), seed_bc_url.clone()],
    ));

    // Strict 2-hop topology: Alice <-> Transit <-> Bob (no direct Alice <-> Bob seed).
    alice_core.reconcile_device_sync_with_isolated_websocket_for_test(WebSocketConfig {
        seed_urls: vec![seed_ab_url],
        ..WebSocketConfig::default()
    });
    bob_core.reconcile_device_sync_with_isolated_websocket_for_test(WebSocketConfig {
        seed_urls: vec![seed_bc_url],
        ..WebSocketConfig::default()
    });

    assert!(alice_core.logged_in.as_ref().unwrap().relay_urls.is_empty());
    assert!(bob_core.logged_in.as_ref().unwrap().relay_urls.is_empty());
    assert!(alice_core.device_sync_has_sibling_tcp_for_test());
    assert!(bob_core.device_sync_has_sibling_tcp_for_test());

    let alice_endpoint = alice_core.device_sync_endpoint_for_test().unwrap();
    let bob_endpoint = bob_core.device_sync_endpoint_for_test().unwrap();
    let alice_npub = alice_endpoint.npub().to_string();
    let bob_npub = bob_endpoint.npub().to_string();
    let transit_npub = transit.npub().to_string();

    runtime.block_on(async {
        // Relay-free non-nearby AppCore endpoints must not run Nostr discovery.
        assert!(
            alice_endpoint
                .local_advertised_endpoints()
                .await
                .unwrap()
                .is_empty(),
            "0-relay Alice must not advertise on Nostr discovery"
        );
        assert!(
            bob_endpoint
                .local_advertised_endpoints()
                .await
                .unwrap()
                .is_empty(),
            "0-relay Bob must not advertise on Nostr discovery"
        );

        tokio::join!(
            wait_for_transport_peer(
                &alice_endpoint,
                seed_ab.npub(),
                "websocket",
                Duration::from_secs(15),
            ),
            wait_for_transport_peer(
                &transit,
                seed_ab.npub(),
                "websocket",
                Duration::from_secs(15),
            ),
            wait_for_transport_peer(
                &transit,
                seed_bc.npub(),
                "websocket",
                Duration::from_secs(15),
            ),
            wait_for_transport_peer(
                &bob_endpoint,
                seed_bc.npub(),
                "websocket",
                Duration::from_secs(15),
            ),
        );

        // Configure only 1-hop WebRTC links to Transit; Alice and Bob never
        // receive each other's WebRTC address.
        alice_endpoint
            .update_peers(vec![
                PeerConfig {
                    npub: bob_npub.clone(),
                    ..PeerConfig::default()
                },
                webrtc_peer_config(&transit_npub),
            ])
            .await
            .unwrap();
        transit
            .update_peers(vec![
                webrtc_peer_config(&alice_npub),
                webrtc_peer_config(&bob_npub),
            ])
            .await
            .unwrap();
        bob_endpoint
            .update_peers(vec![
                PeerConfig {
                    npub: alice_npub.clone(),
                    ..PeerConfig::default()
                },
                webrtc_peer_config(&transit_npub),
            ])
            .await
            .unwrap();

        tokio::join!(
            wait_for_transport_peer(
                &alice_endpoint,
                &transit_npub,
                "webrtc",
                Duration::from_secs(20),
            ),
            wait_for_transport_peer(&transit, &alice_npub, "webrtc", Duration::from_secs(20)),
            wait_for_transport_peer(&transit, &bob_npub, "webrtc", Duration::from_secs(20)),
            wait_for_transport_peer(
                &bob_endpoint,
                &transit_npub,
                "webrtc",
                Duration::from_secs(20),
            ),
        );

        // Tear down BOTH WebSocket bootstrap seeds before any application traffic runs.
        seed_ab.shutdown().await.unwrap();
        seed_bc.shutdown().await.unwrap();

        // Wait until only the direct WebRTC transit links remain connected.
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let alice_links = connected_peer_transports(&alice_endpoint).await;
                let bob_links = connected_peer_transports(&bob_endpoint).await;
                if alice_links == vec![(transit_npub.clone(), Some("webrtc".to_string()))]
                    && bob_links == vec![(transit_npub.clone(), Some("webrtc".to_string()))]
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("WS bootstrap seeds must disconnect leaving only 2-hop WebRTC");
    });

    // 1. Real 2-hop WebRTC sibling device sync (FIPS/TCP) with 0 relays & 0 WS seeds.
    let sync_peer = Keys::generate();
    let sync_chat_id = sync_peer.public_key().to_hex();
    alice_core.apply_runtime_text_message(
        sync_peer.public_key(),
        Some(sync_chat_id.clone()),
        "synced across 2-hop relay-free WebRTC".to_string(),
        200,
        None,
        Some("webrtc-2hop-sync-msg".to_string()),
        None,
    );
    let deadline = Instant::now() + Duration::from_secs(20);
    while !has_device_sync_message(&bob_core, &sync_chat_id, "webrtc-2hop-sync-msg") {
        for (core, receiver) in [(&mut alice_core, &alice_rx), (&mut bob_core, &bob_rx)] {
            while let Ok(message) = receiver.try_recv() {
                core.handle_message(message);
            }
        }
        assert!(
            Instant::now() < deadline,
            "Bob did not receive sibling device-sync message over 2-hop relay-free WebRTC"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    alice_core.delete_chat(&sync_chat_id);
    let deadline = Instant::now() + Duration::from_secs(15);
    while bob_core.threads.contains_key(&sync_chat_id) {
        for (core, receiver) in [(&mut alice_core, &alice_rx), (&mut bob_core, &bob_rx)] {
            while let Ok(message) = receiver.try_recv() {
                core.handle_message(message);
            }
        }
        assert!(
            Instant::now() < deadline,
            "chat deletion did not propagate over 2-hop relay-free WebRTC"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    // 2. Real 2-hop WebRTC nostr-pubsub-fips delivery of a >2 KiB signed event.
    let alice_pubsub = alice_core
        .device_sync
        .as_ref()
        .unwrap()
        .pubsub
        .as_ref()
        .unwrap()
        .clone();
    let bob_pubsub = bob_core
        .device_sync
        .as_ref()
        .unwrap()
        .pubsub
        .as_ref()
        .unwrap()
        .clone();
    let alice_id = test_fips_peer(&alice);
    let bob_id = test_fips_peer(&bob);
    let oversized_event = EventBuilder::new(Kind::Custom(30_078), "x".repeat(2_400))
        .tags([nostr::Tag::identifier("iris-chat/webrtc-2hop-pubsub")])
        .sign_with_keys(&owner)
        .unwrap();
    let expected_id = oversized_event.id;
    runtime.block_on(async {
        alice_pubsub.set_routed_peers(vec![bob_id]).unwrap();
        bob_pubsub.set_routed_peers(vec![alice_id]).unwrap();
        let mut subscription = bob_pubsub
            .subscribe(vec![Filter::new()
                .kind(Kind::Custom(30_078))
                .author(owner.public_key())])
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(15), async {
            while alice_pubsub.connected_peer_count().unwrap_or(0) == 0
                || bob_pubsub.connected_peer_count().unwrap_or(0) == 0
            {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("nostr-pubsub-fips must connect over 2-hop WebRTC");

        alice_pubsub
            .publish(
                VerifiedEvent::try_from(oversized_event).unwrap(),
                EventSource::local_index("webrtc-2hop-test"),
            )
            .await
            .unwrap();

        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let received = subscription
                    .recv()
                    .await
                    .expect("pubsub subscription remained open");
                if received.event.as_event().id == expected_id {
                    break;
                }
            }
        })
        .await
        .expect("Bob must receive >2 KiB pubsub event over 2-hop relay-free WebRTC");

        // Strict 2-hop WebRTC invariant holds after all application traffic.
        assert_eq!(
            connected_peer_transports(&alice_endpoint).await,
            vec![(transit_npub.clone(), Some("webrtc".to_string()))],
            "Alice must remain connected only to Transit via WebRTC (strict 2-hop)"
        );
        assert_eq!(
            connected_peer_transports(&bob_endpoint).await,
            vec![(transit_npub.clone(), Some("webrtc".to_string()))],
            "Bob must remain connected only to Transit via WebRTC (strict 2-hop)"
        );
    });

    alice_core.stop_device_sync_now();
    bob_core.stop_device_sync_now();
    runtime.block_on(transit.shutdown()).unwrap();
}
