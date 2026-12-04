use super::*;

fn block_carrier_test_core(label: &str, owner: &Keys, device: &Keys) -> AppCore {
    let mut core = logged_in_test_core(label, owner, device);
    // Publication tasks cannot run until the test explicitly polls this runtime.
    core.runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    core
}

async fn block_carrier_endpoint(
    keys: &Keys,
    bind: &str,
    peer: Option<(&Keys, &str)>,
) -> Arc<fips_core::FipsEndpoint> {
    use fips_core::config::{PeerConfig, TransportInstances, UdpConfig};
    let mut config = fips_core::Config::new();
    config.node.routing.mode = fips_core::config::RoutingMode::ReplyLearned;
    config.node.control.enabled = false;
    config.node.discovery.nostr.enabled = false;
    config.node.discovery.lan.enabled = false;
    config.transports.udp = TransportInstances::Single(UdpConfig {
        bind_addr: Some(bind.to_owned()),
        advertise_on_nostr: Some(false),
        public: Some(false),
        accept_connections: Some(true),
        ..Default::default()
    });
    if let Some((peer, address)) = peer {
        config.peers = vec![PeerConfig::new(test_fips_peer(peer).npub(), "udp", address)];
    }
    Arc::new(
        fips_core::FipsEndpoint::builder()
            .config(config)
            .identity_nsec(keys.secret_key().to_secret_hex())
            .without_system_tun()
            .bind()
            .await
            .unwrap(),
    )
}

fn queue_block_carrier_events(core: &mut AppCore, recipient: &Keys, target: &str) -> Vec<Event> {
    let transport_keys = Keys::generate();
    let other = Keys::generate().public_key().to_hex();
    [target, &other, "group:shared"]
        .into_iter()
        .enumerate()
        .map(|(index, chat)| {
            let event = EventBuilder::new(Kind::Custom(1060), format!("queued {index}"))
                .tag(nostr::Tag::parse(["header", "test"]).unwrap())
                .tag(nostr::Tag::parse(["v", "2"]).unwrap())
                .sign_with_keys(&transport_keys)
                .unwrap();
            assert!(publish_pairwise_for_test(
                core,
                event.clone(),
                recipient.public_key(),
                chat,
                Some(format!("inner-{index}")),
            ));
            event
        })
        .collect()
}

#[test]
fn private_block_cancels_unpolled_mesh_publication_and_preserves_other_chats() {
    use fips_core::config::PeerConfig;
    use nostr_pubsub::EventBus;
    use nostr_pubsub_fips::{FipsPubsubClient, FipsPubsubClientOptions};
    let owner = Keys::generate();
    let device = Keys::generate();
    let target = Keys::generate().public_key().to_hex();
    let mut core = block_carrier_test_core("block-mesh-task", &owner, &device);
    let endpoint = core
        .runtime
        .block_on(block_carrier_endpoint(&device, "127.0.0.1:0", None));
    let provider_keys = Keys::generate();
    let provider_endpoint =
        core.runtime
            .block_on(block_carrier_endpoint(&provider_keys, "127.0.0.1:0", None));
    let provider_address = core
        .runtime
        .block_on(provider_endpoint.bound_udp_listen_addrs())
        .unwrap()[0];
    let provider = core
        .runtime
        .block_on(FipsPubsubClient::start(
            provider_endpoint.clone(),
            FipsPubsubClientOptions {
                accept_anonymous_publications: true,
                max_inbound_routed_peers: 8,
                query_timeout: Duration::from_millis(100),
                ..Default::default()
            },
        ))
        .unwrap();
    let client = Arc::new(
        core.runtime
            .block_on(FipsPubsubClient::start_receive_only_with_public_authors(
                endpoint.clone(),
                FipsPubsubClientOptions {
                    query_timeout: Duration::from_millis(100),
                    ..Default::default()
                },
                core.mesh_public_service_authors(),
            ))
            .unwrap(),
    );
    let (tcp, _records) = DeviceSyncTcpSender::test_channel(4, 1024);
    core.install_device_sync_sender_for_test(endpoint.clone(), tcp, Vec::new());
    core.device_sync.as_mut().unwrap().pubsub = Some(client.clone());
    core.device_sync.as_mut().unwrap().private_providers =
        Some(Arc::new(mesh_pubsub::PrivateMeshProviders::new(
            vec![PeerConfig::new(
                provider_endpoint.npub(),
                "udp",
                provider_address.to_string(),
            )],
            None,
            vec![provider_endpoint.identity()],
            Vec::new(),
        )));
    let events = queue_block_carrier_events(&mut core, &Keys::generate(), &target);
    core.set_user_blocked(&target, true);
    let seen = core.runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let seen = provider
                    .query(
                        vec![Filter::new().ids(events.iter().map(|event| event.id))],
                        Default::default(),
                    )
                    .await
                    .unwrap()
                    .events
                    .into_iter()
                    .map(|event| {
                        assert_ne!(
                            event.source.id.as_str(),
                            endpoint.pubkey_hex(),
                            "private publication must not use the identified live endpoint"
                        );
                        assert_ne!(
                            event.source.id.as_str(),
                            endpoint.npub(),
                            "private publication must not use the identified live endpoint"
                        );
                        event.event.as_event().id
                    })
                    .collect::<std::collections::BTreeSet<_>>();
                assert!(
                    !seen.contains(&events[0].id),
                    "cancelled private copy reached the provider"
                );
                if seen.len() == 2 {
                    break seen;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("unrelated and group copies must reach the approved anonymous provider")
    });
    assert_eq!(
        seen,
        [events[1].id, events[2].id].into_iter().collect(),
        "blocked task cannot reach the remote provider; unrelated and group work still publishes"
    );
    core.runtime.block_on(async {
        client.shutdown_shared().await;
        provider.shutdown().await;
        provider_endpoint.shutdown().await.unwrap();
        endpoint.shutdown().await.unwrap();
    });
}

#[test]
fn private_block_cancels_unpolled_nearby_publication_and_preserves_other_chats() {
    let owner = Keys::generate();
    let device = Keys::generate();
    let recipient = Keys::generate();
    let target = Keys::generate().public_key().to_hex();
    let mut core = block_carrier_test_core("block-nearby-task", &owner, &device);
    let reserve = || std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let left_socket = reserve();
    let right_socket = reserve();
    let left_address = left_socket.local_addr().unwrap().to_string();
    let right_address = right_socket.local_addr().unwrap().to_string();
    drop((left_socket, right_socket));
    let (endpoint, receiver_endpoint, receiver) = core.runtime.block_on(async {
        let left =
            block_carrier_endpoint(&device, &left_address, Some((&recipient, &right_address)))
                .await;
        let right =
            block_carrier_endpoint(&recipient, &right_address, Some((&device, &left_address)))
                .await;
        let receiver = right
            .register_service_receiver(fips_nearby::FIPS_NEARBY_PORT)
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if device_sync_pair_is_connected([
                    (&left, &test_fips_peer(&recipient)),
                    (&right, &test_fips_peer(&device)),
                ])
                .await
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("isolated authenticated UDP peers connect");
        (left, right, receiver)
    });
    let (tcp, _records) = DeviceSyncTcpSender::test_channel(4, 1024);
    core.install_device_sync_sender_for_test(endpoint.clone(), tcp, Vec::new());
    core.device_sync.as_mut().unwrap().nearby_enabled = true;
    core.preferences.nearby_enabled = true;
    core.preferences.nearby_mailbag_enabled = true;
    let events = queue_block_carrier_events(&mut core, &recipient, &target);
    core.set_user_blocked(&target, true);
    let seen = core.runtime.block_on(async {
        let mut seen = std::collections::BTreeSet::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let mut datagrams = Vec::new();
            if tokio::time::timeout_at(deadline, receiver.recv_batch_into(&mut datagrams, 16))
                .await
                .is_err()
            {
                break;
            }
            for datagram in datagrams {
                if let Some(fips_nearby::FipsNearbyPacket::Event { event_id, .. }) =
                    fips_nearby::FipsNearbyPacket::decode(datagram.data.as_slice())
                {
                    seen.insert(event_id);
                }
            }
        }
        seen
    });
    assert_eq!(
        seen,
        [events[1].id.to_hex(), events[2].id.to_hex()]
            .into_iter()
            .collect(),
        "forgotten outbox entries cannot escape through a cloned nearby task"
    );
    core.runtime.block_on(async {
        endpoint.shutdown().await.unwrap();
        receiver_endpoint.shutdown().await.unwrap();
    });
}
