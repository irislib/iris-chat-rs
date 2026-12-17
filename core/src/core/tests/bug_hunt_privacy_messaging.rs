use super::*;
use crate::core::device_sync_tcp::DeviceSyncTcpSender;

#[test]
fn bug1_identified_mesh_pubsub_never_sends_sibling_pubkey_for_kind_1059_on_wire() {
    use fips_core::config::{Config, PeerConfig, RoutingMode, TransportInstances, UdpConfig};
    use fips_core::FipsEndpoint;
    use fips_tcp_endpoint::FipsTcpEndpoint;
    use nostr_pubsub::{FipsPubsubWireCodec, FipsPubsubWireMessage};
    use nostr_pubsub_fips::{
        FipsPubsubClient, FipsPubsubClientOptions, FIPS_NOSTR_PUBSUB_SERVICE_PORT,
    };

    let owner = Keys::generate();
    let device = Keys::generate();
    let sibling = Keys::generate();
    let owner_hex = owner.public_key().to_hex();
    let device_hex = device.public_key().to_hex();
    let sibling_hex = sibling.public_key().to_hex();
    let sibling_npub = sibling.public_key().to_bech32().unwrap();

    let (mut core, _, _dir) =
        logged_in_test_core_with_updates("bug1-mesh-1059-wire", &owner, &device);
    let now = unix_now().get();
    core.app_keys.insert(
        owner_hex.clone(),
        KnownAppKeys {
            owner_pubkey_hex: owner_hex,
            created_at_secs: now,
            devices: vec![
                KnownAppKeyDevice {
                    identity_pubkey_hex: device_hex.clone(),
                    created_at_secs: now,
                    device_label: None,
                    client_label: None,
                    label_updated_at_secs: 0,
                },
                KnownAppKeyDevice {
                    identity_pubkey_hex: sibling_hex.clone(),
                    created_at_secs: now,
                    device_label: None,
                    client_label: None,
                    label_updated_at_secs: 0,
                },
            ],
        },
    );
    let plan = core
        .compute_protocol_subscription_plan()
        .expect("protocol subscription plan");
    assert!(
        plan.invite_authors.contains(&device_hex) && plan.invite_authors.contains(&sibling_hex),
        "plan must include both local and sibling devices in kind 1059 invite_authors"
    );
    let invite_response_hex = core
        .protocol_engine
        .as_ref()
        .and_then(|engine| engine.local_invite_response_pubkey())
        .expect("local invite response pubkey")
        .to_hex();

    let (provider_endpoint, local_endpoint, client, wire_handle, stop_tx) =
        core.runtime.block_on(async {
            let mut provider_cfg = Config::new();
            provider_cfg.node.routing.mode = RoutingMode::ReplyLearned;
            provider_cfg.node.control.enabled = false;
            provider_cfg.node.discovery.nostr.enabled = false;
            provider_cfg.node.discovery.local.enabled = false;
            provider_cfg.node.discovery.lan.enabled = false;
            provider_cfg.transports.udp = TransportInstances::Single(UdpConfig {
                bind_addr: Some("127.0.0.1:0".into()),
                advertise_on_nostr: Some(false),
                accept_connections: Some(true),
                ..Default::default()
            });
            let provider_keys = Keys::generate();
            let provider_endpoint = Arc::new(
                FipsEndpoint::builder()
                    .config(provider_cfg)
                    .identity_nsec(provider_keys.secret_key().to_secret_hex())
                    .without_system_tun()
                    .bind()
                    .await
                    .unwrap(),
            );
            let provider_addr = provider_endpoint.bound_udp_listen_addrs().await.unwrap()[0];
            let mut tcp = FipsTcpEndpoint::bind(
                provider_endpoint.clone(),
                FIPS_NOSTR_PUBSUB_SERVICE_PORT,
                fips_tcp::Config::default(),
                73,
            )
            .await
            .unwrap();

            let mut local_cfg = Config::new();
            local_cfg.node.routing.mode = RoutingMode::ReplyLearned;
            local_cfg.node.control.enabled = false;
            local_cfg.node.discovery.nostr.enabled = false;
            local_cfg.node.discovery.local.enabled = false;
            local_cfg.node.discovery.lan.enabled = false;
            local_cfg.transports.udp = TransportInstances::Single(UdpConfig {
                bind_addr: Some("127.0.0.1:0".into()),
                advertise_on_nostr: Some(false),
                accept_connections: Some(true),
                ..Default::default()
            });
            local_cfg.peers = vec![PeerConfig::new(
                provider_endpoint.npub(),
                "udp",
                provider_addr.to_string(),
            )];
            let local_endpoint = Arc::new(
                FipsEndpoint::builder()
                    .config(local_cfg)
                    .identity_nsec(device.secret_key().to_secret_hex())
                    .without_system_tun()
                    .bind()
                    .await
                    .unwrap(),
            );
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let peers = local_endpoint.peers().await.unwrap();
                    if peers
                        .iter()
                        .any(|peer| peer.connected && peer.npub == provider_endpoint.npub())
                    {
                        break;
                    }
                    sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("local FIPS endpoint connects to provider");

            let client = Arc::new(
                FipsPubsubClient::start_receive_only_with_public_authors(
                    local_endpoint.clone(),
                    FipsPubsubClientOptions {
                        routed_peers: vec![provider_endpoint.identity()],
                        ..Default::default()
                    },
                    core.mesh_public_service_authors(),
                )
                .await
                .unwrap(),
            );

            let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();
            let expected_invite = invite_response_hex.clone();
            let expected_source = local_endpoint.npub().to_string();
            let wire_handle = tokio::spawn(async move {
                let codec = FipsPubsubWireCodec::default();
                let start = std::time::Instant::now();
                let mut inputs =
                    std::collections::HashMap::<fips_tcp::ConnectionId, Vec<u8>>::new();
                let mut transcript: Vec<(String, serde_json::Value)> = Vec::new();
                let mut saw_invite_req_at: Option<std::time::Instant> = None;
                let _ = tokio::time::timeout(Duration::from_secs(15), async {
                    loop {
                        if stop_rx.try_recv().is_ok() {
                            break;
                        }
                        if let Some(at) = saw_invite_req_at {
                            if at.elapsed() >= Duration::from_millis(300) {
                                break;
                            }
                        }
                        let now_ms = u64::try_from(start.elapsed().as_millis()).unwrap();
                        let _ =
                            tokio::time::timeout(Duration::from_millis(20), tcp.receive(now_ms))
                                .await;
                        tcp.poll(now_ms).await.unwrap();
                        while let Some(id) = tcp.accept() {
                            inputs.insert(id, Vec::new());
                        }
                        let ids = inputs.keys().copied().collect::<Vec<_>>();
                        for id in ids {
                            if tcp.state(id).is_none() {
                                inputs.remove(&id);
                                continue;
                            }
                            let source = tcp.peer(id).unwrap().npub();
                            let buf = inputs.get_mut(&id).unwrap();
                            buf.extend(tcp.read(id, 65_536, now_ms).await.unwrap());
                            while let Some(header) = buf.get(..4) {
                                let len = u32::from_be_bytes(header.try_into().unwrap()) as usize;
                                let Some(frame) = buf.get(4..4 + len) else {
                                    break;
                                };
                                let message = codec.decode_frame(frame).unwrap();
                                let value: serde_json::Value =
                                    serde_json::from_slice(frame).unwrap();
                                buf.drain(..4 + len);
                                if matches!(message, FipsPubsubWireMessage::Req { .. }) {
                                    if source == expected_source
                                        && value.to_string().contains(&expected_invite)
                                        && saw_invite_req_at.is_none()
                                    {
                                        saw_invite_req_at = Some(std::time::Instant::now());
                                    }
                                    transcript.push((source.clone(), value));
                                }
                            }
                        }
                    }
                })
                .await;
                transcript
            });

            (
                provider_endpoint,
                local_endpoint,
                client,
                wire_handle,
                stop_tx,
            )
        });

    let (tcp_sender, _records) = DeviceSyncTcpSender::test_channel(4, 1024);
    core.install_device_sync_sender_for_test(local_endpoint.clone(), tcp_sender, Vec::new());
    core.device_sync.as_mut().unwrap().pubsub = Some(client.clone());
    core.reconcile_mesh_protocol_subscriptions();

    let identified_groups = core
        .device_sync
        .as_ref()
        .unwrap()
        .protocol_subscriptions
        .groups
        .clone();
    assert!(
        !serde_json::to_string(&identified_groups)
            .unwrap()
            .contains(&sibling_hex),
        "identified FIPS subscription groups must not contain sibling pubkey"
    );

    let transcript = core.runtime.block_on(async {
        let transcript = wire_handle.await.unwrap();
        let _ = stop_tx.send(());
        transcript
    });
    let identified_reqs: Vec<&serde_json::Value> = transcript
        .iter()
        .filter(|(source, _)| source == local_endpoint.npub())
        .map(|(_, frame)| frame)
        .collect();
    assert!(
        identified_reqs
            .iter()
            .any(|frame| frame.to_string().contains(&invite_response_hex)),
        "wire transcript must observe real identified REQ frames carrying kind 1059 #p"
    );
    for frame in &identified_reqs {
        let serialized = frame.to_string();
        assert!(
            !serialized.contains(&sibling_hex) && !serialized.contains(&sibling_npub),
            "identified FIPS REQ frame leaked sibling device pubkey: {serialized}"
        );
    }

    core.runtime.block_on(async {
        client.shutdown_shared().await;
    });
    core.stop_device_sync_now();
    core.runtime.block_on(async {
        let _ = local_endpoint.shutdown().await;
        provider_endpoint.shutdown().await.unwrap();
    });
}

#[test]
fn bug2_forged_group_wake_and_cross_sender_cached_preview_are_rejected() {
    let (mut farm, group_id, chat_id) = private_group_wake_farm();
    let victim_body = "secret group message from alice";
    farm.send(0, &chat_id, victim_body);
    let (valid_broadcast, wakes) = private_group_wake_events(&mut farm, &group_id);

    // Positive control: authentic signed group wake decodes cleanly.
    let valid_wake_json = serde_json::json!({
        "v": 1,
        "type": "group-wake",
        "event": valid_broadcast,
    })
    .to_string();
    assert!(crate::core::private_group_wake::decode(&valid_wake_json).is_some());

    // Deliver Alice's authentic wake to Bob so its cached preview exists under `valid_broadcast.id`.
    let receiver_owner = farm.owners[1].public_key();
    let receiver_device = farm.devices[1].keys.public_key();
    let alice_wake = wakes
        .iter()
        .find(|event| queued_for_device(&farm.devices[0].core, event, receiver_device))
        .unwrap()
        .clone();
    farm.devices[1].core.handle_relay_event(alice_wake);
    farm.devices[1].core.persist_best_effort_inner();

    // Warm up Carol's sender key on Bob first so Bob knows Carol's group sender key.
    farm.send(2, &chat_id, "carol warmup");
    farm.pump();
    farm.devices[1].core.persist_best_effort_inner();
    farm.devices[2].core.pending_relay_publishes.clear();

    // Carol produces a fresh valid signed group broadcast in the same group.
    farm.send(2, &chat_id, "carol message");
    let carol_broadcast = sorted_pending_events_for_test(&farm.devices[2].core)
        .into_iter()
        .find(|event| {
            farm.devices[2]
                .core
                .pending_relay_publishes
                .get(&event.id.to_hex())
                .is_some_and(|pending| pending.label == GROUP_DATA_PUBLISH_LABEL)
        })
        .expect("carol signed group broadcast");

    // 1. Forged `wake.event.id` (pointing at Alice's cached event ID without valid signature)
    // must be rejected by both `private_group_wake::decode` and `process_group_outer_event`.
    let mut forged_value = serde_json::to_value(&carol_broadcast).unwrap();
    forged_value["id"] = serde_json::json!(valid_broadcast.id.to_hex());
    let forged_event: Event = serde_json::from_value(forged_value).unwrap();
    assert!(forged_event.verify().is_err());

    let forged_wake_json = serde_json::json!({
        "v": 1,
        "type": "group-wake",
        "event": forged_event,
    })
    .to_string();
    assert!(
        crate::core::private_group_wake::decode(&forged_wake_json).is_none(),
        "forged group wake event ID must be rejected during decode"
    );
    let engine_result = farm.devices[1]
        .core
        .protocol_engine
        .as_mut()
        .unwrap()
        .process_group_outer_event(&forged_event)
        .unwrap();
    assert!(
        engine_result.events.is_empty()
            && !engine_result.pending
            && engine_result.source_event_count == 0,
        "process_group_outer_event must reject unverified forged outer events"
    );

    // 2. Even if a database row for Alice's message is keyed by Carol's valid event ID,
    // authenticated group mobile push must bind the cached preview to Carol's sender identity
    // and never leak Alice's cached body.
    let data_dir = farm.devices[1]._dir.path().to_string_lossy().into_owned();
    let conn = rusqlite::Connection::open(
        std::path::Path::new(&data_dir).join(crate::core::storage::CORE_DB_FILENAME),
    )
    .unwrap();
    conn.execute(
        "UPDATE messages SET source_event_id = ?1 WHERE source_event_id = ?2",
        rusqlite::params![carol_broadcast.id.to_hex(), valid_broadcast.id.to_hex()],
    )
    .unwrap();
    drop(conn);

    // Consume Carol's broadcast in Bob's engine first so the NSE hits the cached-preview fallback.
    farm.devices[1]
        .core
        .protocol_engine
        .as_mut()
        .unwrap()
        .process_group_outer_event(&carol_broadcast)
        .unwrap();
    let carol_wake_rumor = UnsignedEvent::new(
        farm.owners[2].public_key(),
        carol_broadcast.created_at,
        Kind::Custom(crate::core::private_group_wake::GROUP_WAKE_KIND as u16),
        [],
        serde_json::json!({
            "v": 1,
            "type": "group-wake",
            "event": carol_broadcast,
        })
        .to_string(),
    );
    let carol_send = farm.devices[2]
        .core
        .protocol_engine
        .as_mut()
        .unwrap()
        .send_direct_unsigned_event_to_peer_only(
            receiver_owner,
            &chat_id,
            carol_wake_rumor,
            unix_now(),
        )
        .unwrap();
    let carol_wake = pairwise_event_for_device(&carol_send.effects, receiver_device)
        .expect("carol wake envelope");
    let preview = decrypt_mobile_push_notification(
        data_dir,
        receiver_owner.to_hex(),
        farm.devices[1].keys.secret_key().to_secret_hex(),
        serde_json::json!({"event": carol_wake}).to_string(),
    );
    assert!(
        !preview.should_show && preview.body.is_empty(),
        "cached preview belonging to another sender must be suppressed: {:?}",
        preview
    );
}

#[test]
fn bug3_over_512_discovery_authors_caps_plan_and_decouples_group_subscriptions() {
    let owner = Keys::generate();
    let device = Keys::generate();
    let mut core = logged_in_test_core("bug3-discovery-cap", &owner, &device);

    // Add 600 peers across threads so raw discovery exceeds the 512 author cap.
    let active_peer = Keys::generate().public_key().to_hex();
    core.ensure_thread_record(&active_peer, 1);
    core.active_chat_id = Some(active_peer.clone());
    for i in 0..600_u64 {
        let peer_hex = Keys::generate().public_key().to_hex();
        core.ensure_thread_record(&peer_hex, 100 + i);
    }

    let plan = core
        .compute_protocol_subscription_plan()
        .expect("plan with >512 peers");
    assert!(
        plan.roster_authors.contains(&owner.public_key().to_hex()),
        "local owner must remain uncapped in roster_authors"
    );
    assert!(
        plan.roster_authors.contains(&active_peer),
        "active chat peer must be prioritized within the discovery budget"
    );
    let (_, discovery_filters) =
        core.split_private_discovery_filters(build_protocol_subscription_filters(&plan));
    let discovery_authors = discovery_filters
        .iter()
        .filter_map(|filter| filter.authors.as_ref())
        .flatten()
        .collect::<std::collections::BTreeSet<_>>();
    assert!(
        discovery_authors.len() <= 512,
        "discovery authors must be capped at 512, got {}",
        discovery_authors.len()
    );
    assert!(
        core.private_discovery_subscriptions(discovery_filters)
            .is_ok(),
        "capped discovery plan must succeed without failing reconciliation"
    );

    // Even when an oversized discovery filter (>512 authors) fails private_discovery_subscriptions,
    // group_data_subscription must still be constructed independently.
    let oversized_authors: Vec<PublicKey> = (0..520).map(|_| Keys::generate().public_key()).collect();
    let oversized_filter = vec![Filter::new().kind(Kind::Metadata).authors(oversized_authors)];
    assert!(core
        .private_discovery_subscriptions(oversized_filter)
        .is_err());
    let group_author = Keys::generate().public_key().to_hex();
    assert!(
        core.group_data_subscription(&[group_author]).is_some(),
        "group_data_subscription must not be blocked by discovery errors"
    );
}

#[test]
fn bug4_blocked_group_member_gets_no_receipts_and_blocked_admin_controls_rejected() {
    let mut farm = GroupScaleFarm::new(&[1, 1, 1]);
    farm.pump();
    let bob_pk = farm.owners[1].public_key();
    let carol_pk = farm.owners[2].public_key();
    farm.devices[0].core.create_group(
        "Receipts & Admin Block",
        &[bob_pk.to_hex(), carol_pk.to_hex()],
    );
    farm.pump();
    let group_id = farm.devices[0].core.groups.keys().next().unwrap().clone();
    let chat_id = group_chat_id(&group_id);
    // Promote Bob to admin as well.
    farm.devices[0]
        .core
        .set_group_admin(&group_id, &bob_pk.to_hex(), true);
    farm.pump();
    for device in &mut farm.devices {
        device
            .core
            .handle_action(AppAction::SetMessageRequestAccepted {
                chat_id: chat_id.clone(),
            });
        device.core.preferences.send_read_receipts = true;
    }

    // Carol sends a group message; Bob blocks Carol BEFORE receipts flush/send.
    farm.send(2, &chat_id, "from carol before block");
    farm.pump();
    let carol_msg_id = farm.devices[1].core.threads[&chat_id]
        .messages
        .iter()
        .find(|m| m.body == "from carol before block")
        .expect("carol message on bob")
        .id
        .clone();
    farm.devices[1].core.pending_relay_publishes.clear();
    farm.devices[1].core.set_user_blocked(&carol_pk.to_hex(), true);
    farm.devices[1].core.flush_all_pending_delivered_receipts_for_test();
    farm.devices[1]
        .core
        .mark_messages_seen(&chat_id, &[carol_msg_id]);
    let carol_device_pk = farm.devices[2].keys.public_key();
    let receipts_to_carol = sorted_pending_events_for_test(&farm.devices[1].core)
        .into_iter()
        .filter(|event| queued_for_device(&farm.devices[1].core, event, carol_device_pk))
        .count();
    assert_eq!(
        receipts_to_carol, 0,
        "must not send delivered or seen receipts to a blocked group member"
    );

    // Carol blocks Bob (a group admin). Bob's CHAT_SETTINGS_KIND, GROUP_INVITE_JOIN_NOTICE_KIND,
    // and DeviceSyncRecord::GroupSettings must all be rejected by Carol.
    let now = unix_now().get();
    farm.devices[2].core.set_user_blocked(&bob_pk.to_hex(), true);
    let settings_body = r#"{"type":"chat-settings","v":1,"messageTtlSeconds":300}"#;
    let (settings_rumor, _) = runtime_rumor_json(bob_pk, CHAT_SETTINGS_KIND, settings_body, now, vec![]);
    farm.devices[2]
        .core
        .apply_group_decrypted_event(GroupIncomingEvent::Message(
            nostr_double_ratchet::GroupReceivedMessage {
                group_id: group_id.clone(),
                sender_owner: ndr_owner_pubkey(bob_pk),
                sender_device: None,
                body: settings_rumor.into_bytes(),
                revision: 2,
            },
        ));
    assert_eq!(
        farm.devices[2].core.chat_message_ttl_seconds.get(&chat_id),
        None,
        "blocked admin CHAT_SETTINGS_KIND must be rejected"
    );
    assert!(
        !farm.devices[2].core.capture_device_sync_control(
            &chat_id,
            "blocked-admin-ttl-sync",
            &bob_pk.to_hex(),
            now,
            CHAT_SETTINGS_KIND,
            settings_body,
            &[],
        ),
        "blocked admin DeviceSyncRecord::GroupSettings must be rejected"
    );
    let join_notice_body = serde_json::json!({
        "v": 1,
        "member": carol_pk.to_hex(),
        "revision": 1,
    })
    .to_string();
    let (join_rumor, _) = runtime_rumor_json(
        bob_pk,
        groups::GROUP_INVITE_JOIN_NOTICE_KIND,
        &join_notice_body,
        now,
        vec![],
    );
    farm.devices[2]
        .core
        .apply_group_decrypted_event(GroupIncomingEvent::Message(
            nostr_double_ratchet::GroupReceivedMessage {
                group_id: group_id.clone(),
                sender_owner: ndr_owner_pubkey(bob_pk),
                sender_device: None,
                body: join_rumor.into_bytes(),
                revision: 2,
            },
        ));
    assert!(
        !farm.devices[2].core.threads[&chat_id]
            .messages
            .iter()
            .any(|m| m.body == "You joined via invite link"),
        "blocked admin GROUP_INVITE_JOIN_NOTICE_KIND must be rejected"
    );
}

#[test]
fn bug5_blocking_group_poster_preserves_unblocked_unread_and_hide_toggle_rehydrates() {
    let owner = Keys::generate();
    let device = Keys::generate();
    let alice = Keys::generate();
    let bob = Keys::generate();
    let mallory = Keys::generate();
    let (mut core, _, _dir) =
        logged_in_test_core_with_updates("bug5-group-unread-block", &owner, &device);
    core.app_store.bind_account(owner.public_key()).unwrap();

    // Case 1: Block Mallory after 3 unread messages; subsequent unblocked message from Alice
    // must show unread_count == 1 (not swallowed by Mallory's 3 hidden unread rows).
    let g1 = "group-no-swallow";
    let c1 = group_chat_id(g1);
    core.groups.insert(
        g1.into(),
        test_group_snapshot(
            g1,
            "No Swallow",
            owner.public_key(),
            vec![owner.public_key(), alice.public_key(), mallory.public_key()],
            vec![owner.public_key()],
            1,
        ),
    );
    core.preferences.hide_blocked_group_messages = true;
    for i in 1..=3_u64 {
        core.push_incoming_message_from(
            &c1,
            Some(format!("m-{i}")),
            format!("spam {i}"),
            10 + i,
            None,
            Some("Mallory".into()),
            Some(mallory.public_key().to_hex()),
            None,
        );
    }
    assert_eq!(core.threads[&c1].unread_count, 3);
    core.set_user_blocked(&mallory.public_key().to_hex(), true);
    core.rebuild_state();
    assert_eq!(core.threads[&c1].unread_count, 0);
    assert_eq!(
        core.state
            .chat_list
            .iter()
            .find(|c| c.chat_id == c1)
            .unwrap()
            .unread_count,
        0
    );
    core.push_incoming_message_from(
        &c1,
        Some("alice-after".into()),
        "hello from alice".into(),
        50,
        None,
        Some("Alice".into()),
        Some(alice.public_key().to_hex()),
        None,
    );
    core.rebuild_state();
    assert_eq!(
        core.state
            .chat_list
            .iter()
            .find(|c| c.chat_id == c1)
            .unwrap()
            .unread_count,
        1,
        "blocking Mallory must not swallow subsequent unread messages from Alice"
    );

    // Case 2: Interleaved [Alice, Bob, Mallory2] + inactive thread where only Mallory2's latest
    // preview is in memory, then toggling SetHideBlockedGroupMessages re-hydrates from SQLite.
    let mallory2 = Keys::generate();
    core.preferences.hide_blocked_group_messages = false;
    let g2 = "group-hide-toggle";
    let c2 = group_chat_id(g2);
    core.groups.insert(
        g2.into(),
        test_group_snapshot(
            g2,
            "Hide Toggle",
            owner.public_key(),
            vec![
                owner.public_key(),
                alice.public_key(),
                bob.public_key(),
                mallory2.public_key(),
            ],
            vec![owner.public_key()],
            1,
        ),
    );
    core.push_incoming_message_from(
        &c2,
        Some("a1".into()),
        "alice visible".into(),
        100,
        None,
        Some("Alice".into()),
        Some(alice.public_key().to_hex()),
        None,
    );
    core.push_incoming_message_from(
        &c2,
        Some("b1".into()),
        "bob visible".into(),
        110,
        None,
        Some("Bob".into()),
        Some(bob.public_key().to_hex()),
        None,
    );
    core.push_incoming_message_from(
        &c2,
        Some("m1".into()),
        "mallory latest".into(),
        120,
        None,
        Some("Mallory2".into()),
        Some(mallory2.public_key().to_hex()),
        None,
    );
    core.persist_best_effort_inner();
    core.set_user_blocked(&mallory2.public_key().to_hex(), true);
    // Simulate inactive thread holding only Mallory's latest preview in memory.
    core.threads
        .get_mut(&c2)
        .unwrap()
        .messages
        .retain(|m| m.id == "m1");
    core.handle_action(AppAction::SetHideBlockedGroupMessages { enabled: true });

    let summary = core
        .state
        .chat_list
        .iter()
        .find(|c| c.chat_id == c2)
        .expect("group summary after hide toggle");
    assert_eq!(
        summary.last_message_preview.as_deref(),
        Some("bob visible"),
        "toggling SetHideBlockedGroupMessages must re-hydrate visible preview from SQLite"
    );
    assert_eq!(
        summary.unread_count, 2,
        "Alice and Bob unread messages must both remain counted"
    );
    let persisted = core.app_store.load_thread(&c2, 10).unwrap().unwrap();
    assert_eq!(persisted.unread_count, 2);
}

#[test]
fn bug6_expiring_messages_reconciles_unread_rehydrates_and_filters_reads() {
    let owner = Keys::generate();
    let device = Keys::generate();
    let peer = Keys::generate();
    let chat_id = peer.public_key().to_hex();
    let (mut core, _, _dir) =
        logged_in_test_core_with_updates("bug6-message-expiry", &owner, &device);
    let (tx, rx) = flume::unbounded();
    core.core_sender = tx;

    let now = unix_now().get();
    let old_keep = test_chat_message(&chat_id, "keep-old", "expiryneedle surviving", now - 60, false);
    let mut unloaded_exp =
        test_chat_message(&chat_id, "exp-unloaded", "expiryneedle unloaded", now - 30, false);
    unloaded_exp.expires_at_secs = Some(now);
    let mut loaded_exp =
        test_chat_message(&chat_id, "exp-loaded", "expiryneedle loaded", now - 10, false);
    loaded_exp.expires_at_secs = Some(now);

    core.threads.insert(
        chat_id.clone(),
        ThreadRecord {
            chat_id: chat_id.clone(),
            unread_count: 3,
            updated_at_secs: now - 10,
            messages: vec![old_keep, unloaded_exp, loaded_exp],
            draft: String::new(),
        },
    );
    core.persist_best_effort_inner();

    // Simulate inactive thread keeping only the latest expiring message in memory.
    core.threads
        .get_mut(&chat_id)
        .unwrap()
        .messages
        .retain(|m| m.id == "exp-loaded");

    // 1. Even before pruning runs, FTS and visible page queries must exclude expires_at <= now.
    core.rebuild_state();
    let fts_hits = core
        .app_store
        .search_messages_fts("expiryneedle", Some(&chat_id), 10)
        .unwrap();
    assert_eq!(
        fts_hits.iter().map(|h| h.message_id.as_str()).collect::<Vec<_>>(),
        vec!["keep-old"],
        "FTS search must not return already-expired rows"
    );
    let shared = core.app_store.shared();
    let mut state = core.state.clone();
    state.current_chat = None;
    let recent_page = crate::core::chat_snapshot_from_state_and_db(&state, Some(&shared), &chat_id, 10)
        .expect("recent page");
    assert_eq!(
        recent_page.messages.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        vec!["keep-old"],
        "paginated scrollback must not return already-expired rows"
    );
    let before_page = crate::core::chat_snapshot_before_from_state_and_db(
        &state,
        Some(&shared),
        &chat_id,
        "exp-loaded",
        10,
    )
    .expect("before page");
    assert_eq!(
        before_page.messages.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        vec!["keep-old"],
        "scrollback-before page must not return already-expired rows"
    );

    // 2. Boundary condition: expires_at == now must schedule an immediate prune (not skip).
    core.schedule_next_message_expiry();
    let mut got_prune_event = false;
    while let Ok(msg) = rx.recv_timeout(Duration::from_secs(2)) {
        if let CoreMsg::Internal(event) = msg {
            if matches!(*event, InternalEvent::PruneExpiredMessages { .. }) {
                got_prune_event = true;
                break;
            }
        }
    }
    assert!(
        got_prune_event,
        "expires_at == now must schedule an immediate prune event"
    );

    // 3. Pruning must decrement unread_count for BOTH loaded and unloaded expired messages,
    // and re-hydrate the emptied thread so its preview is not blank.
    let removed = core.prune_expired_messages(now);
    assert_eq!(removed, 2);
    let thread = &core.threads[&chat_id];
    assert_eq!(thread.unread_count, 1);
    assert_eq!(
        thread.messages.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        vec!["keep-old"],
        "emptied thread must re-hydrate older non-expired messages"
    );
    let persisted = core.app_store.load_thread(&chat_id, 10).unwrap().unwrap();
    assert_eq!(persisted.unread_count, 1);
    assert_eq!(persisted.messages.len(), 1);
    assert_eq!(persisted.messages[0].id, "keep-old");
}

#[test]
fn bug7_peer_kind5_delete_decrements_unread_and_out_of_order_tombstone_suppresses_badge() {
    let owner = Keys::generate();
    let device = Keys::generate();
    let peer = Keys::generate();
    let chat_id = peer.public_key().to_hex();
    let (mut core, _, _dir) =
        logged_in_test_core_with_updates("bug7-kind5-unread", &owner, &device);
    core.preferences.send_read_receipts = false;
    core.preferences.desktop_notifications_enabled = true;
    core.accept_direct_peer(&chat_id);
    core.rebuild_state();

    let now = unix_now().get();
    // 1. Out-of-order: peer's kind 5 delete arrives BEFORE the original message.
    let (oob_original, oob_id) =
        runtime_rumor_json(peer.public_key(), CHAT_MESSAGE_KIND, "retracted", now - 5, vec![]);
    let (oob_delete, _) = runtime_rumor_json(
        peer.public_key(),
        MESSAGE_DELETE_KIND,
        "",
        now,
        vec![vec!["e".into(), oob_id], vec!["k".into(), "14".into()]],
    );
    core.apply_decrypted_runtime_message(peer.public_key(), None, oob_delete, None);
    let prev_chats = core.state.chat_list.clone();

    core.apply_decrypted_runtime_message(peer.public_key(), None, oob_original, None);
    core.rebuild_state();

    assert_eq!(core.threads[&chat_id].unread_count, 0);
    assert_eq!(core.threads[&chat_id].updated_at_secs, 0);
    assert!(core.threads[&chat_id].messages[0].deleted_for_everyone);
    assert!(core.threads[&chat_id].messages[0].body.is_empty());
    let notices = crate::core::notifications::decide_notifications(
        &prev_chats,
        &core.state.chat_list,
        &core.state.preferences,
        false,
        None,
    );
    assert!(
        notices.is_empty(),
        "out-of-order already-deleted message must not emit a New message notification"
    );

    // 2. In-order: two unread messages arrive, peer deletes one -> unread decrements 2 -> 1
    // in both memory and SQLite, and re-projecting never double-decrements.
    for (id, offset) in [("msg-live-1", 2_u64), ("msg-live-2", 1_u64)] {
        core.push_incoming_message_from(
            &chat_id,
            Some(id.into()),
            format!("hello {id}"),
            now - offset,
            None,
            None,
            Some(chat_id.clone()),
            None,
        );
    }
    core.persist_best_effort_inner();
    assert_eq!(core.threads[&chat_id].unread_count, 2);

    let (live_delete, _) = runtime_rumor_json(
        peer.public_key(),
        MESSAGE_DELETE_KIND,
        "",
        now,
        vec![
            vec!["e".into(), "msg-live-1".into()],
            vec!["k".into(), "14".into()],
        ],
    );
    core.apply_decrypted_runtime_message(peer.public_key(), None, live_delete, None);
    assert_eq!(core.threads[&chat_id].unread_count, 1);
    assert_eq!(
        core.app_store.load_thread(&chat_id, 10).unwrap().unwrap().unread_count,
        1
    );
    // Re-running projection on an already-deleted message must be idempotent.
    assert!(core.project_message_mutations(&chat_id, "msg-live-1"));
    assert_eq!(core.threads[&chat_id].unread_count, 1);
}

#[test]
fn bug8_reactions_on_unloaded_paginated_history_persist_to_sqlite() {
    let owner = Keys::generate();
    let device = Keys::generate();
    let peer = Keys::generate();
    let chat_id = peer.public_key().to_hex();
    let (mut core, _, _dir) =
        logged_in_test_core_with_updates("bug8-unloaded-reactions", &owner, &device);
    let now = unix_now().get();

    let old_msg = test_chat_message(&chat_id, "old-history-msg", "old body", now - 500, false);
    let recent_msg = test_chat_message(&chat_id, "recent-msg", "recent body", now - 10, false);
    core.threads.insert(
        chat_id.clone(),
        ThreadRecord {
            chat_id: chat_id.clone(),
            unread_count: 0,
            updated_at_secs: now - 10,
            messages: vec![old_msg, recent_msg],
            draft: String::new(),
        },
    );
    core.persist_best_effort_inner();

    // Unload old message from memory (simulating >80 message pagination).
    core.threads
        .get_mut(&chat_id)
        .unwrap()
        .messages
        .retain(|m| m.id == "recent-msg");

    // Outgoing toggle_reaction on unloaded message persists to SQLite.
    core.toggle_reaction(&chat_id, "old-history-msg", "🔥");
    let stored = core
        .app_store
        .load_messages_around(&chat_id, "old-history-msg", 0, 0)
        .unwrap();
    assert_eq!(stored.len(), 1);
    assert!(
        stored[0]
            .reactions
            .iter()
            .any(|r| r.emoji == "🔥" && r.count == 1 && r.reacted_by_me),
        "outgoing reaction on unloaded message must persist to SQLite"
    );

    // Incoming reaction on unloaded message also persists directly to SQLite.
    core.apply_incoming_reaction_to_chat(&chat_id, "old-history-msg", &chat_id, "👍");
    let stored = core
        .app_store
        .load_messages_around(&chat_id, "old-history-msg", 0, 0)
        .unwrap();
    assert!(stored[0].reactions.iter().any(|r| r.emoji == "🔥" && r.count == 1));
    assert!(
        stored[0].reactions.iter().any(|r| r.emoji == "👍" && r.count == 1),
        "incoming reaction on unloaded message must persist to SQLite"
    );
}

#[test]
fn bug9_group_invite_join_notice_buffers_updates_sqlite_and_respects_owner_leave_boundary() {
    let admin = Keys::generate();
    let bob = Keys::generate();
    let carol = Keys::generate();
    let mut core = logged_in_test_core("bug9-invite-join-notice", &bob, &Keys::generate());
    for (pk, name) in [
        (admin.public_key(), "Admin"),
        (bob.public_key(), "Bob"),
        (carol.public_key(), "Carol"),
    ] {
        core.owner_profiles.insert(
            pk.to_hex(),
            OwnerProfileRecord {
                display_name: Some(name.into()),
                ..Default::default()
            },
        );
    }

    let group_id = "invite-notice-group";
    let chat_id = group_chat_id(group_id);
    let rev1 = test_group_snapshot(
        group_id,
        "Crew",
        admin.public_key(),
        vec![admin.public_key(), bob.public_key()],
        vec![admin.public_key()],
        1,
    );
    core.apply_group_decrypted_event(GroupIncomingEvent::MetadataUpdated(rev1.clone()));

    // 1. Out-of-order: rev-2 invite-join notice arrives BEFORE MetadataUpdated rev 2.
    let rev2_notice = serde_json::json!({
        "v": 1,
        "member": carol.public_key().to_hex(),
        "revision": 2,
    })
    .to_string();
    core.apply_group_invite_join_notice(&chat_id, admin.public_key(), &rev2_notice);

    let mut rev2 = rev1.clone();
    rev2.revision = 2;
    rev2.members.push(ndr_owner_pubkey(carol.public_key()));
    core.apply_group_decrypted_event(GroupIncomingEvent::MetadataUpdated(rev2.clone()));
    assert_eq!(
        core.threads[&chat_id].messages.last().unwrap().body,
        "Carol joined via invite link",
        "buffered out-of-order invite join notice must replay when rev 2 arrives"
    );

    // 2. Rename after leave: rev 3 Carol leaves (leave notice carries Carol's owner pubkey),
    // Carol renames to "Caroline", rev 4 Carol is manually re-added, and rev 5 Carol leaves again.
    // An untracked stale notice must NOT cross Carol's leave notice to rewrite rev 4's manual add!
    let mut rev3 = rev2.clone();
    rev3.revision = 3;
    rev3.members
        .retain(|m| *m != ndr_owner_pubkey(carol.public_key()));
    core.apply_group_decrypted_event(GroupIncomingEvent::MetadataUpdated(rev3.clone()));
    assert_eq!(
        core.threads[&chat_id]
            .messages
            .last()
            .unwrap()
            .system_notice_owner_pubkey_hex
            .as_deref(),
        Some(carol.public_key().to_hex().as_str())
    );
    // Manual add at rev 4, then Carol leaves at rev 5, then Carol renames to "Caroline" and is re-added at rev 6.
    let mut rev4 = rev3.clone();
    rev4.revision = 4;
    rev4.members.push(ndr_owner_pubkey(carol.public_key()));
    core.apply_group_decrypted_event(GroupIncomingEvent::MetadataUpdated(rev4.clone()));
    let rev4_notice_id = core.threads[&chat_id].messages.last().unwrap().id.clone();

    let mut rev5 = rev4.clone();
    rev5.revision = 5;
    rev5.members
        .retain(|m| *m != ndr_owner_pubkey(carol.public_key()));
    core.apply_group_decrypted_event(GroupIncomingEvent::MetadataUpdated(rev5.clone()));

    // Carol renames herself after leaving so text matching "Caroline left the group" wouldn't match "Carol left the group".
    core.owner_profiles
        .get_mut(&carol.public_key().to_hex())
        .unwrap()
        .display_name = Some("Caroline".into());
    // Re-add Carol at rev 6, but keep rev 6's add notice absent so scan reaches rev 5's leave notice.
    core.groups.get_mut(group_id).unwrap().revision = 6;
    core.groups
        .get_mut(group_id)
        .unwrap()
        .members
        .push(ndr_owner_pubkey(carol.public_key()));
    core.group_member_add_notice_ids.clear();
    let rev6_notice = serde_json::json!({
        "v": 1,
        "member": carol.public_key().to_hex(),
        "revision": 6,
    })
    .to_string();
    core.apply_group_invite_join_notice(&chat_id, admin.public_key(), &rev6_notice);
    assert_eq!(
        core.threads[&chat_id]
            .messages
            .iter()
            .find(|m| m.id == rev4_notice_id)
            .unwrap()
            .body,
        "Carol was added to the group",
        "owner pubkey leave boundary must stop rewrite even after display name changes"
    );

    // 3. Unloaded notice in SQLite: add Dave at rev 7, persist, unload thread messages,
    // clear tracking map, then apply kind 10463 -> SQLite row is rewritten.
    let dave = Keys::generate();
    core.owner_profiles.insert(
        dave.public_key().to_hex(),
        OwnerProfileRecord {
            display_name: Some("Dave".into()),
            ..Default::default()
        },
    );
    let mut rev7 = core.groups[group_id].clone();
    rev7.revision = 7;
    rev7.members.push(ndr_owner_pubkey(dave.public_key()));
    core.apply_group_decrypted_event(GroupIncomingEvent::MetadataUpdated(rev7));
    let dave_notice_id = core.threads[&chat_id].messages.last().unwrap().id.clone();
    core.persist_best_effort_inner();
    core.threads.get_mut(&chat_id).unwrap().messages.clear();
    core.group_member_add_notice_ids.clear();

    let rev7_notice = serde_json::json!({
        "v": 1,
        "member": dave.public_key().to_hex(),
        "revision": 7,
    })
    .to_string();
    core.apply_group_invite_join_notice(&chat_id, admin.public_key(), &rev7_notice);
    let stored = core
        .app_store
        .load_messages_around(&chat_id, &dave_notice_id, 0, 0)
        .unwrap();
    assert_eq!(stored[0].body, "Dave joined via invite link");
}

#[test]
fn bug10_own_message_mutation_succeeds_under_small_clock_skew() {
    let owner = Keys::generate();
    let device = Keys::generate();
    let (mut core, _, _dir) =
        logged_in_test_core_with_updates("bug10-clock-skew-mutation", &owner, &device);
    let self_chat = owner.public_key().to_hex();
    let future_created_at = unix_now().get().saturating_add(10);

    core.push_outgoing_message_with_id(
        "skew-msg".into(),
        &self_chat,
        "before edit".into(),
        future_created_at,
        None,
        DeliveryState::Sent,
    );
    core.persist_best_effort_inner();

    core.mutate_own_message(&self_chat, "skew-msg", Some("after edit"));
    let edited = core.threads[&self_chat]
        .messages
        .iter()
        .find(|m| m.id == "skew-msg")
        .unwrap();
    assert_eq!(edited.body, "after edit");
    assert_eq!(edited.edit_history.len(), 2);

    core.mutate_own_message(&self_chat, "skew-msg", None);
    let deleted = core.threads[&self_chat]
        .messages
        .iter()
        .find(|m| m.id == "skew-msg")
        .unwrap();
    assert!(deleted.deleted_for_everyone);
}

#[test]
fn bug11_ttl_typing_and_reaction_guards_block_unauthorized_or_blocked_sends() {
    let owner = Keys::generate();
    let device = Keys::generate();
    let admin = Keys::generate();
    let peer = Keys::generate();
    let peer_hex = peer.public_key().to_hex();
    let (mut core, _, _dir) =
        logged_in_test_core_with_updates("bug11-send-guards", &owner, &device);
    core.preferences.send_typing_indicators = true;

    // 1. Non-admin group member cannot change disappearing message TTL.
    let group_id = "non-admin-ttl-group";
    let group_chat = group_chat_id(group_id);
    core.groups.insert(
        group_id.into(),
        test_group_snapshot(
            group_id,
            "Members",
            admin.public_key(),
            vec![admin.public_key(), owner.public_key()],
            vec![admin.public_key()],
            1,
        ),
    );
    core.ensure_thread_record(&group_chat, unix_now().get());
    core.handle_action(AppAction::SetMessageRequestAccepted {
        chat_id: group_chat.clone(),
    });
    core.pending_relay_publishes.clear();
    core.set_chat_message_ttl(&group_chat, Some(300));
    assert_eq!(core.chat_message_ttl_seconds.get(&group_chat), None);
    assert!(core
        .state
        .toast
        .as_deref()
        .is_some_and(|toast| toast.contains("admin")));
    assert!(core.pending_relay_publishes.is_empty());

    // 2. Unaccepted DM message request: TTL and typing/stop_typing are blocked.
    core.push_incoming_message_from(
        &peer_hex,
        Some("req-msg".into()),
        "hi stranger".into(),
        unix_now().get(),
        None,
        None,
        Some(peer_hex.clone()),
        None,
    );
    assert!(core.thread_is_message_request(&peer_hex));
    core.pending_relay_publishes.clear();
    core.set_chat_message_ttl(&peer_hex, Some(300));
    core.send_typing(&peer_hex);
    core.stop_typing(&peer_hex);
    assert_eq!(core.chat_message_ttl_seconds.get(&peer_hex), None);
    assert!(core.pending_relay_publishes.is_empty());

    // 3. Accepted then blocked DM: TTL, typing, stop_typing, and toggle_reaction are blocked.
    core.accept_direct_peer(&peer_hex);
    core.set_user_blocked(&peer_hex, true);
    core.pending_relay_publishes.clear();
    core.set_chat_message_ttl(&peer_hex, Some(300));
    core.send_typing(&peer_hex);
    core.stop_typing(&peer_hex);
    core.toggle_reaction(&peer_hex, "req-msg", "❤");
    assert_eq!(core.chat_message_ttl_seconds.get(&peer_hex), None);
    assert!(core.threads[&peer_hex].messages[0].reactions.is_empty());
    assert!(core.pending_relay_publishes.is_empty());
}

#[test]
fn bug12_extreme_remote_timestamps_clamp_safely_without_overflow_or_hijacking() {
    let owner = Keys::generate();
    let device = Keys::generate();
    let admin = Keys::generate();
    let (mut core, _, _dir) =
        logged_in_test_core_with_updates("bug12-timestamp-clamp", &owner, &device);

    // 1. Runtime rumor parsing clamps u64::MAX created_at and expiration tag.
    let mut raw_event = UnsignedEvent::new(
        admin.public_key(),
        Timestamp::from_secs(u64::MAX),
        Kind::Custom(CHAT_MESSAGE_KIND as u16),
        vec![nostr::Tag::parse(["expiration", &u64::MAX.to_string()]).unwrap()],
        "extreme timestamp",
    );
    raw_event.ensure_id();
    let raw_rumor = serde_json::to_string(&raw_event).unwrap();
    let parsed = parse_runtime_rumor(&raw_rumor).expect("parsed rumor");
    assert_eq!(parsed.created_at_secs, MAX_SAFE_UNIX_SECS);
    assert!(
        message_expiration_from_tags(parsed.tags.iter())
            .is_some_and(|secs| secs <= MAX_SAFE_UNIX_SECS)
    );
    assert_eq!(clamp_safe_unix_secs(u64::MAX), MAX_SAFE_UNIX_SECS);

    // 2. Group MetadataUpdated with u64::MAX timestamps cannot hijack chat list order
    // or overflow SQLite persistence.
    let mut extreme_group = test_group_snapshot(
        "extreme-ts-group",
        "Future",
        admin.public_key(),
        vec![admin.public_key(), owner.public_key()],
        vec![admin.public_key()],
        1,
    );
    extreme_group.created_at = NdrUnixSeconds(u64::MAX);
    extreme_group.updated_at = NdrUnixSeconds(u64::MAX);
    core.apply_group_decrypted_event(GroupIncomingEvent::MetadataUpdated(extreme_group));

    let upper_bound = unix_now().get().saturating_add(300);
    let stored_group = &core.groups["extreme-ts-group"];
    assert!(stored_group.updated_at.get() <= upper_bound);
    assert!(stored_group.created_at.get() <= MAX_SAFE_UNIX_SECS);
    let chat_id = group_chat_id("extreme-ts-group");
    assert!(core.threads[&chat_id].updated_at_secs <= upper_bound);
    core.persist_app_state()
        .expect("clamped group timestamps must persist to SQLite without overflow");
}

#[test]
fn bug13_mobile_push_preview_resolves_owner_nickname_and_group_details_projects_current_chat() {
    let owner = Keys::generate();
    let device = Keys::generate();
    let peer = Keys::generate();
    let peer_hex = peer.public_key().to_hex();
    let (mut core, _, dir) =
        logged_in_test_core_with_updates("bug13-push-and-group-details", &owner, &device);
    core.app_store.bind_account(owner.public_key()).unwrap();
    core.accept_direct_peer(&peer_hex);
    core.owner_profiles.insert(
        peer_hex.clone(),
        OwnerProfileRecord {
            nickname: Some("Bestie Nick".into()),
            display_name: Some("Profile Alice".into()),
            ..Default::default()
        },
    );

    let outer = EventBuilder::new(Kind::Custom(MESSAGE_EVENT_KIND as u16), "opaque")
        .tags([
            nostr::Tag::parse(["v", "2"]).unwrap(),
            nostr::Tag::parse(["header", "hdr"]).unwrap(),
        ])
        .sign_with_keys(&Keys::generate())
        .unwrap();
    core.push_incoming_message_from(
        &peer_hex,
        Some("cached-dm".into()),
        "hello push preview".into(),
        unix_now().get(),
        None,
        Some("NonHexDisplayAuthor".into()),
        Some(peer_hex.clone()),
        Some(outer.id.to_hex()),
    );
    core.persist_best_effort_inner();

    let data_dir = dir.path().to_string_lossy().into_owned();
    let payload = serde_json::json!({"event": outer}).to_string();
    let preview = decrypt_mobile_push_notification(
        data_dir.clone(),
        owner.public_key().to_hex(),
        "unavailable preview key".into(),
        payload.clone(),
    );
    assert!(preview.should_show);
    assert_eq!(
        preview.title, "Bestie Nick",
        "cached preview must resolve sender pubkey from author_owner/chat_id for nickname lookup"
    );
    assert_eq!(preview.body, "hello push preview");

    // Blocking peer_hex must suppress the cached preview even though `author` column is not hex.
    core.set_user_blocked(&peer_hex, true);
    core.persist_best_effort_inner();
    let blocked_preview = decrypt_mobile_push_notification(
        data_dir,
        owner.public_key().to_hex(),
        "unavailable preview key".into(),
        payload,
    );
    assert!(
        !blocked_preview.should_show,
        "cached preview block check must use resolved owner pubkey, not display label"
    );

    // Screen::GroupDetails opened over another active DM projects that group's current_chat
    // (including its message_ttl_seconds), while preserving active_chat_id for Back.
    let other_member = Keys::generate().public_key().to_hex();
    core.create_group("Common Crew", &[other_member]);
    let group_id = core.groups.keys().next().unwrap().clone();
    let group_chat = group_chat_id(&group_id);
    core.set_chat_message_ttl(&group_chat, Some(3600));
    core.active_chat_id = Some(peer_hex.clone());
    core.screen_stack = vec![
        Screen::Chat {
            chat_id: peer_hex.clone(),
        },
        Screen::DirectChatInfo {
            chat_id: peer_hex.clone(),
        },
        Screen::GroupDetails {
            group_id: group_id.clone(),
        },
    ];
    core.rebuild_state();
    let current = core.state.current_chat.as_ref().expect("group current_chat");
    assert_eq!(current.chat_id, group_chat);
    assert_eq!(current.message_ttl_seconds, Some(3600));
    assert_eq!(core.active_chat_id.as_deref(), Some(peer_hex.as_str()));
}
