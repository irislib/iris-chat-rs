use super::{
    crypto::{
        derive_media_key, hex_decode, hex_encode, open_frame, seal_frame, unwrap_sender_key,
        wrap_sender_key, OriginCommitMessage, OriginCommitSigner, OriginCommitVerifier,
        SenderKeyRing,
    },
    forwarder::{CallForwarder, ForwarderSubscriptionEntry},
    subscriptions::{
        aggregate_publisher_demand, compute_viewport_subscriptions, PeerSubscription,
        ReceiverLayerGuard, VideoLayer, ViewportPeer,
    },
    topology::{CallTopology, PeerCapability, SenderHelperRoute},
    wire::{
        build_aad, compute_room_tag, encode_frame, sender_tag_from_peer, CallV4Frame, CallV4Header,
        CallV4Nack, CallV4Receiver, FLAG_DISCARDABLE, FLAG_ENCRYPTED, FLAG_KEYFRAME, TRACK_AUDIO,
        TRACK_VIDEO_HIGH,
    },
};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant},
};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct VectorHeader {
    sender_tag: u32,
    track_id: u8,
    flags: u8,
    key_epoch: u16,
    seq: u32,
    timestamp_us: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct VectorTopology {
    peers: Vec<PeerCapability>,
    eligible_helpers: Vec<String>,
    route_alice: SenderHelperRoute,
    route_mobile: SenderHelperRoute,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConformanceVectors {
    room_id: String,
    room_tag_hex: String,
    alice_secret_hex: String,
    alice_peer_hex: String,
    alice_x_only_hex: String,
    alice_sender_tag: u32,
    bob_secret_hex: String,
    bob_peer_hex: String,
    carol_secret_hex: String,
    carol_peer_hex: String,
    sender_secret_hex: String,
    epoch: u16,
    media_key_hex: String,
    header: VectorHeader,
    aad_hex: String,
    plaintext_hex: String,
    ciphertext_hex: String,
    packets_hex: Vec<String>,
    wrapped_for_bob_hex: String,
    wrapped_for_carol_hex: String,
    origin_commit: OriginCommitMessage,
    topology: VectorTopology,
}

fn fixed_32(hex: &str) -> [u8; 32] {
    hex_decode(hex).unwrap().try_into().unwrap()
}

#[test]
fn matches_typescript_ic04_conformance_vectors_bit_for_bit() {
    let raw = include_str!("vectors.json");
    let v: ConformanceVectors = serde_json::from_str(raw).expect("valid vectors.json");

    // 1. Room tag & sender tag parity.
    let room_tag = compute_room_tag(&v.room_id);
    assert_eq!(hex_encode(&room_tag), v.room_tag_hex);
    assert_eq!(
        sender_tag_from_peer(&v.alice_peer_hex),
        Some(v.alice_sender_tag)
    );

    // 2. HKDF-SHA256 media key derivation parity.
    let sender_secret = fixed_32(&v.sender_secret_hex);
    let media_key = derive_media_key(&sender_secret, &room_tag);
    assert_eq!(hex_encode(&media_key), v.media_key_hex);

    // 3. AAD, ChaCha20-Poly1305 SFrame seal/open, and multi-fragment IC04 packet parity.
    let header = CallV4Header {
        room_tag,
        sender_tag: v.header.sender_tag,
        track_id: v.header.track_id,
        flags: v.header.flags,
        key_epoch: v.header.key_epoch,
        seq: v.header.seq,
        timestamp_us: v.header.timestamp_us,
    };
    assert_eq!(hex_encode(&build_aad(&header)), v.aad_hex);

    let plaintext = hex_decode(&v.plaintext_hex).unwrap();
    let ciphertext = seal_frame(&media_key, &header, &plaintext).expect("seal");
    assert_eq!(hex_encode(&ciphertext), v.ciphertext_hex);

    let packets = encode_frame(&CallV4Frame {
        header,
        payload: ciphertext.clone(),
    });
    let encoded_hex: Vec<String> = packets.iter().map(|p| hex_encode(p)).collect();
    assert_eq!(encoded_hex, v.packets_hex);

    // Reassemble out-of-order from TypeScript packets and decrypt.
    let mut receiver = CallV4Receiver::new(room_tag);
    let now = Instant::now();
    let mut assembled = None;
    for pkt_hex in v.packets_hex.iter().rev() {
        let pkt = hex_decode(pkt_hex).unwrap();
        if let Some(frame) = receiver.receive(&pkt, now) {
            assembled = Some(frame);
        }
    }
    let frame = assembled.expect("reassembled TS IC04 frame");
    assert_eq!(frame.header, header);
    assert_eq!(
        open_frame(&media_key, &frame.header, &frame.payload),
        Some(plaintext.clone())
    );

    // Tampering with any AAD field (e.g. seq or track_id) must fail authentication.
    let mut bad_header = header;
    bad_header.seq += 1;
    assert!(open_frame(&media_key, &bad_header, &ciphertext).is_none());

    // 4. Parity-independent ECDH wrap/unwrap (Alice is 03-parity, Bob & Carol are 02-parity).
    let alice_secret = fixed_32(&v.alice_secret_hex);
    let bob_secret = fixed_32(&v.bob_secret_hex);
    let carol_secret = fixed_32(&v.carol_secret_hex);

    let wrapped_bob = wrap_sender_key(
        &alice_secret,
        &v.bob_peer_hex,
        &room_tag,
        v.epoch,
        &sender_secret,
    )
    .expect("wrap for Bob");
    assert_eq!(wrapped_bob, v.wrapped_for_bob_hex);
    assert_eq!(
        unwrap_sender_key(
            &bob_secret,
            &v.alice_peer_hex,
            &room_tag,
            v.epoch,
            &v.wrapped_for_bob_hex
        ),
        Some(sender_secret)
    );
    // Directional wrap binding prevents reflection back to the sender and rejects epoch 0.
    assert!(unwrap_sender_key(
        &alice_secret,
        &v.bob_peer_hex,
        &room_tag,
        v.epoch,
        &v.wrapped_for_bob_hex
    )
    .is_none());
    assert!(
        wrap_sender_key(&alice_secret, &v.bob_peer_hex, &room_tag, 0, &sender_secret).is_none()
    );

    let wrapped_carol = wrap_sender_key(
        &alice_secret,
        &v.carol_peer_hex,
        &room_tag,
        v.epoch,
        &sender_secret,
    )
    .expect("wrap for Carol");
    assert_eq!(wrapped_carol, v.wrapped_for_carol_hex);
    assert_eq!(
        unwrap_sender_key(
            &carol_secret,
            &v.alice_peer_hex,
            &room_tag,
            v.epoch,
            &v.wrapped_for_carol_hex
        ),
        Some(sender_secret)
    );

    // 5. Verify TypeScript's BIP-340 Schnorr OriginCommitMessage in Rust!
    let mut verifier = OriginCommitVerifier::new(room_tag);
    assert!(verifier.register_sender(v.alice_sender_tag, &fixed_32(&v.alice_x_only_hex)));
    verifier.observe_frame(&header, &ciphertext);
    let res = verifier.verify_commit(&v.origin_commit);
    assert!(res.ok && !res.invalid_signature && res.verified == 1 && res.forged == 0);

    // And Rust-signed commit verifies cleanly too!
    let mut rust_signer = OriginCommitSigner::new(alice_secret, room_tag, v.alice_sender_tag);
    rust_signer.record(&header, &ciphertext);
    let rust_commit = rust_signer.flush().expect("rust commit");
    verifier.observe_frame(&header, &ciphertext);
    let res2 = verifier.verify_commit(&rust_commit);
    assert!(res2.ok && !res2.invalid_signature && res2.verified == 1 && res2.forged == 0);

    // 6. Verify bit-for-bit Rendezvous HRW topology consensus with TypeScript!
    let mut topo = CallTopology::new(v.alice_peer_hex.clone());
    for cap in &v.topology.peers {
        topo.update_capability(cap.clone());
    }
    assert_eq!(topo.eligible_helpers(0), v.topology.eligible_helpers);
    assert_eq!(
        topo.route_for_sender(&v.alice_peer_hex, v.alice_sender_tag, 0),
        v.topology.route_alice
    );
    let mobile_peer = &v.topology.peers[4].peer;
    assert_eq!(
        topo.route_for_sender(mobile_peer, sender_tag_from_peer(mobile_peer).unwrap(), 0),
        v.topology.route_mobile
    );
}

#[test]
fn blind_forwarder_enforces_e2ee_epoch_revocation_nack_cache_aqm_and_forgery_detection() {
    let room_tag = compute_room_tag("rust-blind-sfu-test");
    let alice_secret = [0x11u8; 32];
    let secp = nostr::secp256k1::Secp256k1::new();
    let alice_kp = nostr::secp256k1::Keypair::from_seckey_slice(&secp, &alice_secret).unwrap();
    let (alice_xonly, _) = alice_kp.x_only_public_key();
    let alice_peer = hex_encode(&alice_kp.public_key().serialize());
    let alice_tag = sender_tag_from_peer(&alice_peer).unwrap();

    let mut alice_ring = SenderKeyRing::new(room_tag);
    let (epoch1, secret1) = alice_ring.rotate_local_epoch();
    let mut bob_ring = SenderKeyRing::new(room_tag);
    let mut carol_ring = SenderKeyRing::new(room_tag);
    let now = Instant::now();
    bob_ring.install_remote_key(alice_tag, epoch1, &secret1, now);
    carol_ring.install_remote_key(alice_tag, epoch1, &secret1, now);

    // Blind forwarder has ZERO keys.
    let mut sfu = CallForwarder::new(room_tag);
    let c1 = sfu.set_subscriptions(
        "bob",
        &[ForwarderSubscriptionEntry {
            sender_tag: alice_tag,
            tracks: vec![TRACK_AUDIO, TRACK_VIDEO_HIGH],
        }],
    );
    assert_eq!(c1, vec![(alice_tag, vec![TRACK_AUDIO, TRACK_VIDEO_HIGH])]);
    let c2 = sfu.set_subscriptions(
        "carol",
        &[ForwarderSubscriptionEntry {
            sender_tag: alice_tag,
            tracks: vec![TRACK_VIDEO_HIGH],
        }],
    );
    assert!(
        c2.is_empty(),
        "second subscriber to same layer must NOT duplicate upstream demand"
    );

    let secret_payload = vec![0x42u8; 2500];
    let h1 = CallV4Header {
        room_tag,
        sender_tag: alice_tag,
        track_id: TRACK_VIDEO_HIGH,
        flags: FLAG_KEYFRAME | FLAG_ENCRYPTED,
        key_epoch: epoch1,
        seq: 1,
        timestamp_us: 33_333,
    };
    let ct1 = seal_frame(alice_ring.local_media_key().unwrap(), &h1, &secret_payload).unwrap();
    let pkts = encode_frame(&CallV4Frame {
        header: h1,
        payload: ct1.clone(),
    });
    assert_eq!(pkts.len(), 3);

    // Publisher uploads ONCE; SFU fans out to Bob and Carol.
    let mut bob_rx = CallV4Receiver::new(room_tag);
    let mut carol_rx = CallV4Receiver::new(room_tag);
    for (idx, pkt) in pkts.iter().enumerate() {
        let decisions = sfu.ingest_datagram(&alice_peer, pkt, now, |_| 0);
        assert_eq!(decisions.len(), 2);
        for d in decisions {
            if d.dst == "bob" {
                // Drop fragment 1 to test local SFU NACK cache repair!
                if idx != 1 {
                    assert!(bob_rx.receive(&d.packet, now).is_none());
                }
            } else if d.dst == "carol" {
                let _ = carol_rx.receive(&d.packet, now);
            }
        }
    }
    // Bob requests NACK after 45ms and recovers directly from SFU cache without touching Alice.
    let nacks = bob_rx.missing_nacks(now + Duration::from_millis(45));
    assert_eq!(
        nacks,
        vec![CallV4Nack {
            sender_tag: alice_tag,
            track_id: TRACK_VIDEO_HIGH,
            seq: 1,
            missing: vec![1]
        }]
    );
    let repaired = sfu.resolve_nack("bob", &nacks[0], now + Duration::from_millis(45));
    assert_eq!(repaired.len(), 1);
    let bob_frame = bob_rx
        .receive(&repaired[0], now + Duration::from_millis(50))
        .expect("recovered");
    assert_eq!(
        open_frame(
            &bob_ring.remote_media_key(alice_tag, epoch1, now).unwrap(),
            &bob_frame.header,
            &bob_frame.payload
        ),
        Some(secret_payload.clone())
    );
    assert_eq!(sfu.stats().nacks_served_locally, 1);

    // Keyframe storm coalescing: 2nd request within 500ms is suppressed.
    assert!(sfu.should_forward_keyframe(alice_tag, TRACK_VIDEO_HIGH, now));
    assert!(!sfu.should_forward_keyframe(
        alice_tag,
        TRACK_VIDEO_HIGH,
        now + Duration::from_millis(200)
    ));
    assert!(sfu.should_forward_keyframe(
        alice_tag,
        TRACK_VIDEO_HIGH,
        now + Duration::from_millis(600)
    ));

    // AQM: discardable temporal enhancement frames drop first when a subscriber queue hits 60% (>=76), while audio & keyframes pass.
    let disc_hdr = CallV4Header {
        flags: FLAG_DISCARDABLE | FLAG_ENCRYPTED,
        seq: 2,
        ..h1
    };
    let disc_pkt = &encode_frame(&CallV4Frame {
        header: disc_hdr,
        payload: vec![9; 200],
    })[0];
    let aqm_decisions = sfu.ingest_datagram(&alice_peer, disc_pkt, now, |dst| {
        if dst == "carol" {
            80
        } else {
            0
        }
    });
    assert_eq!(aqm_decisions.len(), 1);
    assert_eq!(aqm_decisions[0].dst, "bob");
    assert_eq!(sfu.stats().dropped_discardable, 1);

    // Epoch revocation: Carol leaves, Alice rotates epoch and wraps ONLY for Bob.
    let (epoch2, secret2) = alice_ring.rotate_local_epoch();
    bob_ring.install_remote_key(alice_tag, epoch2, &secret2, now);
    let h2 = CallV4Header {
        key_epoch: epoch2,
        seq: 3,
        ..h1
    };
    let ct2 = seal_frame(
        alice_ring.local_media_key().unwrap(),
        &h2,
        b"AFTER-CAROL-LEFT",
    )
    .unwrap();
    assert_eq!(
        open_frame(
            &bob_ring.remote_media_key(alice_tag, epoch2, now).unwrap(),
            &h2,
            &ct2
        ),
        Some(b"AFTER-CAROL-LEFT".to_vec())
    );
    assert!(carol_ring
        .remote_media_key(alice_tag, epoch2, now)
        .is_none());
    assert!(open_frame(
        &carol_ring.remote_media_key(alice_tag, epoch1, now).unwrap(),
        &h2,
        &ct2
    )
    .is_none());

    // Forgery detection: key-holding forwarder injects fake ciphertext for seq 3; Alice's real Schnorr commit catches it!
    let mut signer = OriginCommitSigner::new(alice_secret, room_tag, alice_tag);
    signer.record(&h2, &ct2);
    let real_commit = signer.flush().unwrap();
    let forged_ct = seal_frame(
        alice_ring.local_media_key().unwrap(),
        &h2,
        b"FORGED-BY-HELPER",
    )
    .unwrap();
    let mut verifier = OriginCommitVerifier::new(room_tag);
    verifier.register_sender(alice_tag, &alice_xonly.serialize());
    verifier.observe_frame(&h2, &forged_ct);
    let verdict = verifier.verify_commit(&real_commit);
    assert!(
        !verdict.ok && !verdict.invalid_signature && verdict.forged == 1 && verdict.verified == 0
    );
}

#[test]
fn viewport_subscriptions_demand_and_receiver_layer_guard_isolate_viewers() {
    let peers: Vec<ViewportPeer> = (0..6)
        .map(|i| ViewportPeer {
            peer: format!("peer-{i}"),
            video_enabled: true,
            screen_sharing: false,
        })
        .collect();
    let subs = compute_viewport_subscriptions(&peers, Some("peer-2"), 4, &BTreeSet::new(), None);
    assert_eq!(subs["peer-2"].video, VideoLayer::High);
    assert_eq!(
        subs.values()
            .filter(|s| s.video != VideoLayer::None)
            .count(),
        4
    );
    assert!(subs.values().all(|s| s.audio));

    let demand = aggregate_publisher_demand(&BTreeMap::from([
        (
            "bob".into(),
            PeerSubscription {
                audio: true,
                video: VideoLayer::Low,
                screen: false,
            },
        ),
        (
            "carol".into(),
            PeerSubscription {
                audio: true,
                video: VideoLayer::High,
                screen: false,
            },
        ),
    ]));
    assert!(demand.want_low && demand.want_high && !demand.want_screen);

    let mut guard = ReceiverLayerGuard::new(0.12, 3000);
    assert_eq!(
        guard.report("alice", VideoLayer::High, 30, 20, 1000),
        VideoLayer::Low
    );
    assert!(guard.is_degraded("alice"));
    assert_eq!(
        guard.report("alice", VideoLayer::Low, 15, 15, 2000),
        VideoLayer::Low
    );
    assert_eq!(
        guard.report("alice", VideoLayer::Low, 15, 15, 1000),
        VideoLayer::High
    );
    assert!(!guard.is_degraded("alice"));
}

#[test]
fn benchmark_rust_sframe_chacha20_poly1305_throughput() {
    let room_tag = compute_room_tag("bench-room");
    let key = derive_media_key(&[0x77u8; 32], &room_tag);
    let payload = vec![0xabu8; 5000];
    let mut header = CallV4Header {
        room_tag,
        sender_tag: 0x1234_5678,
        track_id: TRACK_VIDEO_HIGH,
        flags: FLAG_ENCRYPTED,
        key_epoch: 1,
        seq: 0,
        timestamp_us: 0,
    };
    // Warmup
    let ct = seal_frame(&key, &header, &payload).unwrap();
    assert_eq!(open_frame(&key, &header, &ct).unwrap().len(), payload.len());

    let iters = 1000u32;
    let t0 = Instant::now();
    for seq in 0..iters {
        header.seq = seq;
        let ct = seal_frame(&key, &header, &payload).unwrap();
        let plain = open_frame(&key, &header, &ct).unwrap();
        assert_eq!(plain.len(), 5000);
    }
    let elapsed_us = t0.elapsed().as_micros();
    let per_roundtrip_us = elapsed_us as f64 / f64::from(iters);
    println!(
        "RUST_IC04_BENCHMARK 5KB_seal_plus_open_us={per_roundtrip_us:.2} total_1000_ms={:.2}",
        elapsed_us as f64 / 1000.0
    );
    // Sanity bound: hardware-accelerated BoringSSL ChaCha20-Poly1305 should easily stay well under 500 us/frame.
    assert!(per_roundtrip_us < 500.0);
}
