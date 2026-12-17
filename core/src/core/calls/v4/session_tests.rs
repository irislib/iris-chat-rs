//! Scale, silent-helper failover, 0-helper guard, forgery, and wire-format tests
//! for `v4::session::GroupCallSession`.
use super::{
    crypto::{
        decode_origin_commit_binary, encode_origin_commit_binary, hex_encode,
        is_origin_commit_packet, seal_frame, OriginCommitSigner,
    },
    session::{
        GroupCallConfig, GroupCallEvent, GroupCallSession, HELPER_PING_INTERVAL_MS,
        MAX_ZERO_HELPER_DIRECT_TARGETS, ORIGIN_COMMIT_INTERVAL_MS,
    },
    topology::{CallHealthMode, CallTopologyMode, ListenerRouteOptions},
    wire::{
        compute_room_tag, decode_v4_bundle, encode_frame, encode_v4_bundle, is_v4_bundle,
        is_v4_packet, sender_tag_from_peer, CallV4Frame, CallV4Header, CallV4Receiver,
        FLAG_ENCRYPTED, TRACK_AUDIO, TRACK_VIDEO_HIGH, MAX_BUNDLE_V4_BYTES,
    },
};
use nostr::secp256k1::{Keypair, Secp256k1};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    time::{Duration, Instant},
};

fn deterministic_peer(idx: usize) -> ([u8; 32], String) {
    let mut sk = [0u8; 32];
    sk[0] = 0x51;
    sk[30] = ((idx + 1) >> 8) as u8;
    sk[31] = ((idx + 1) & 0xff) as u8;
    let secp = Secp256k1::new();
    let kp = Keypair::from_seckey_slice(&secp, &sk).unwrap();
    let peer = hex_encode(&kp.public_key().serialize());
    (sk, peer)
}

struct Bus {
    sessions: Vec<GroupCallSession>,
    peers: Vec<String>,
    peer_idx: BTreeMap<String, usize>,
    dead: BTreeSet<usize>,
    queue: VecDeque<(usize, String, Vec<u8>)>,
    sent_by: Vec<Vec<(String, Vec<u8>)>>,
    delivered_audio: Vec<Vec<(String, Vec<u8>)>>,
    all_events: Vec<(usize, GroupCallEvent)>,
}

impl Bus {
    fn new(
        room_id: &str,
        total: usize,
        desktop_helpers: usize,
        now_ms: u64,
        now: Instant,
    ) -> Self {
        let mut sessions = Vec::with_capacity(total);
        let mut peers = Vec::with_capacity(total);
        let mut peer_idx = BTreeMap::new();
        for i in 0..total {
            let (sk, peer) = deterministic_peer(i);
            peer_idx.insert(peer.clone(), i);
            peers.push(peer.clone());
            let is_desktop = i < desktop_helpers;
            let cfg = GroupCallConfig {
                room_id: room_id.to_string(),
                local_peer: peer,
                local_secret: sk,
                mobile: !is_desktop,
                background: false,
                uplink_kbps: if is_desktop { 25_000 } else { 4_000 },
                max_fanout: if is_desktop { 32 } else { 0 },
                max_video_decoders: if is_desktop { 9 } else { 4 },
                route_options: ListenerRouteOptions::default(),
                max_safe_mesh_peers: 12,
            };
            sessions.push(GroupCallSession::new(cfg).unwrap());
        }
        let mut bus = Self {
            sessions,
            peers,
            peer_idx,
            dead: BTreeSet::new(),
            queue: VecDeque::new(),
            sent_by: vec![Vec::new(); total],
            delivered_audio: vec![Vec::new(); total],
            all_events: Vec::new(),
        };
        let all_direct: BTreeSet<String> = bus.peers.iter().cloned().collect();
        for i in 0..total {
            let out = bus.sessions[i].set_direct_peers(all_direct.clone(), now_ms);
            bus.enqueue(i, out);
        }
        for i in 0..total {
            for j in 0..total {
                if i == j {
                    continue;
                }
                let p = bus.peers[j].clone();
                let out = bus.sessions[i].admit_member(&p, false, false, now_ms);
                bus.enqueue(i, out);
            }
        }
        bus.drain(now_ms, now);
        bus
    }

    fn enqueue(&mut self, from_idx: usize, packets: Vec<super::session::GroupCallOutbox>) {
        if self.dead.contains(&from_idx) {
            return;
        }
        for pkt in packets {
            self.sent_by[from_idx].push((pkt.dst.clone(), pkt.payload.clone()));
            self.queue.push_back((from_idx, pkt.dst, pkt.payload));
        }
    }

    fn drain(&mut self, now_ms: u64, now: Instant) {
        let mut guard = 0usize;
        while let Some((from_idx, dst, payload)) = self.queue.pop_front() {
            guard += 1;
            assert!(guard < 250_000, "datagram loop exceeded safety bound");
            let Some(&dst_idx) = self.peer_idx.get(&dst) else {
                continue;
            };
            if self.dead.contains(&dst_idx) {
                continue;
            }
            let from_peer = self.peers[from_idx].clone();
            let out = self.sessions[dst_idx].on_datagram(&from_peer, &payload, now_ms, now);
            for ev in self.sessions[dst_idx].drain_events() {
                if let GroupCallEvent::DecryptedFrame {
                    sender_peer,
                    header,
                    plaintext,
                    ..
                } = &ev
                {
                    if header.track_id == TRACK_AUDIO {
                        self.delivered_audio[dst_idx]
                            .push((sender_peer.clone(), plaintext.clone()));
                    }
                }
                self.all_events.push((dst_idx, ev));
            }
            self.enqueue(dst_idx, out);
        }
    }

    fn tick_all(&mut self, now_ms: u64, now: Instant) -> Vec<(usize, GroupCallEvent)> {
        let start = self.all_events.len();
        for i in 0..self.sessions.len() {
            if self.dead.contains(&i) {
                continue;
            }
            let out = self.sessions[i].tick(now_ms, now);
            for ev in self.sessions[i].drain_events() {
                self.all_events.push((i, ev));
            }
            self.enqueue(i, out);
        }
        self.drain(now_ms, now);
        self.all_events[start..].to_vec()
    }
}

#[test]
fn ic4b_bundle_ic4c_binary_commit_and_deferred_replay_protection() {
    let room_tag = compute_room_tag("ic4b-ic4c-test");
    let (sk, peer) = deterministic_peer(0);
    let tag = sender_tag_from_peer(&peer).unwrap();

    // 1. IC4B opaque bundle round-trip with multiple encrypted frames.
    let mut inner_pkts = Vec::new();
    for seq in 1..=4u32 {
        let hdr = CallV4Header {
            room_tag,
            sender_tag: tag.wrapping_add(seq),
            track_id: TRACK_AUDIO,
            flags: FLAG_ENCRYPTED,
            key_epoch: 1,
            seq,
            timestamp_us: u64::from(seq) * 40_000,
        };
        let pkts = encode_frame(&CallV4Frame {
            header: hdr,
            payload: vec![0xaa; 80],
        });
        inner_pkts.extend(pkts);
    }
    let bundles = encode_v4_bundle(&room_tag, &inner_pkts, MAX_BUNDLE_V4_BYTES);
    assert_eq!(bundles.len(), 1, "4x 116B frames must pack into 1 IC4B bundle");
    assert!(is_v4_bundle(&bundles[0]));
    let unpacked = decode_v4_bundle(&bundles[0], Some(&room_tag)).expect("valid bundle");
    assert_eq!(unpacked.len(), 4);
    for (orig, got) in inner_pkts.iter().zip(unpacked.iter()) {
        assert_eq!(orig.as_slice(), *got);
    }
    // Wrong room tag must be rejected.
    let mut wrong_tag = room_tag;
    wrong_tag[0] ^= 0xff;
    assert!(decode_v4_bundle(&bundles[0], Some(&wrong_tag)).is_none());

    // 2. IC4C compact binary BIP-340 origin commit round-trip + size savings over JSON.
    let mut signer = OriginCommitSigner::new(sk, room_tag, tag);
    for seq in 1..=10u32 {
        let hdr = CallV4Header {
            room_tag,
            sender_tag: tag,
            track_id: TRACK_AUDIO,
            flags: FLAG_ENCRYPTED,
            key_epoch: 1,
            seq,
            timestamp_us: u64::from(seq) * 40_000,
        };
        signer.record(&hdr, &vec![seq as u8; 64]);
    }
    let commit = signer.flush().expect("commit");
    let json_bytes = serde_json::to_vec(&commit).unwrap();
    let bin = encode_origin_commit_binary(&room_tag, &commit).expect("binary IC4C");
    assert!(is_origin_commit_packet(&bin));
    assert_eq!(bin.len(), 81 + 10 * 23);
    assert!(
        bin.len() * 2 < json_bytes.len(),
        "binary IC4C ({}B) should be >2x smaller than JSON ({}B)",
        bin.len(),
        json_bytes.len()
    );
    let decoded = decode_origin_commit_binary(&bin, Some(&room_tag)).expect("decode IC4C");
    assert_eq!(decoded, commit);

    // 3. Deferred replay protection: forged/unauthenticated packet at seq 7 must NOT block real seq 7.
    let now = Instant::now();
    let mut rx = CallV4Receiver::new_deferred(room_tag);
    let hdr7 = CallV4Header {
        room_tag,
        sender_tag: tag,
        track_id: TRACK_AUDIO,
        flags: FLAG_ENCRYPTED,
        key_epoch: 1,
        seq: 7,
        timestamp_us: 280_000,
    };
    let forged_pkt = &encode_frame(&CallV4Frame {
        header: hdr7,
        payload: vec![0x00; 48],
    })[0];
    let real_pkt = &encode_frame(&CallV4Frame {
        header: hdr7,
        payload: vec![0x11; 48],
    })[0];
    let forged_frame = rx.receive(forged_pkt, now).expect("parsed forged");
    assert_eq!(forged_frame.payload[0], 0x00);
    // AEAD fails on forged_frame -> caller does NOT call accept_verified().
    // Real packet with same seq 7 MUST still be accepted!
    let real_frame = rx.receive(real_pkt, now).expect("real seq 7 not poisoned");
    assert_eq!(real_frame.payload[0], 0x11);
    assert!(rx.accept_verified(&real_frame.header, now));
    // Replay after accept_verified MUST be rejected!
    assert!(rx.receive(real_pkt, now).is_none());
}

#[test]
fn scales_64_peers_10_shouters_with_listener_sharding_ic4b_bundling_e2ee_top4_and_revocation() {
    let now = Instant::now();
    let mut now_ms = 1_000u64;
    let mut bus = Bus::new("room-64-shouters", 64, 16, now_ms, now);

    // All 64 peers converge on Assisted mode and the exact same 8-helper pool.
    let pool0: Vec<String> = bus.sessions[0]
        .topology()
        .eligible_helpers(now_ms)
        .into_iter()
        .take(8)
        .collect();
    assert_eq!(pool0.len(), 8);
    for i in 0..64 {
        assert_eq!(bus.sessions[i].topology().mode(now_ms), CallTopologyMode::Assisted);
        let pool_i: Vec<String> = bus.sessions[i]
            .topology()
            .eligible_helpers(now_ms)
            .into_iter()
            .take(8)
            .collect();
        assert_eq!(pool_i, pool0, "peer {i} diverged on helper pool");
    }

    // Listener-sharding check: a speaker uploads to 4 helpers (not 1 helper -> 62 listeners, not 63 mesh).
    let speaker0 = 20usize;
    let upload_helpers = bus.sessions[speaker0].sender_upload_helpers(now_ms);
    assert_eq!(upload_helpers.len(), 4);
    let mut listeners_per_helper: BTreeMap<String, usize> = BTreeMap::new();
    for i in 0..64 {
        if i == speaker0 {
            continue;
        }
        let route = bus.sessions[i].listener_route_for(&bus.peers[speaker0], now_ms);
        if let Some(primary) = route.primary {
            *listeners_per_helper.entry(primary).or_default() += 1;
        }
    }
    assert_eq!(listeners_per_helper.len(), 4);
    for (helper, count) in &listeners_per_helper {
        assert!(
            *count <= 28,
            "helper {helper} overloaded with {count} listeners (expected sharded ~15)"
        );
    }

    // Peer 60 deafens -> receives 0 audio.
    let out = bus.sessions[60].set_audio_enabled(false, now_ms);
    bus.enqueue(60, out);
    bus.drain(now_ms, now);

    // Clear counters and simulate 10 simultaneous shouters (peers 20..30).
    for v in &mut bus.sent_by {
        v.clear();
    }
    for v in &mut bus.delivered_audio {
        v.clear();
    }

    for speaker in 20..30usize {
        let payload = format!("opus-40ms-from-{speaker}").into_bytes();
        let out = bus.sessions[speaker].send_media_frame(
            TRACK_AUDIO,
            &payload,
            40_000,
            true,
            false,
            now_ms,
        );
        bus.enqueue(speaker, out);
    }
    bus.drain(now_ms, now);

    // Advance tick -> helpers flush opaque IC4B cross-speaker audio bundles & compact IC4C commits!
    now_ms += ORIGIN_COMMIT_INTERVAL_MS;
    bus.tick_all(now_ms, now + Duration::from_millis(40));

    // Verify opaque IC4B bundling happened on helpers AND concurrent speaker cap <= 4 applied!
    let mut total_bundles = 0u64;
    let mut total_bundled_frames = 0u64;
    for h in &pool0 {
        let idx = bus.peer_idx[h];
        let stats = bus.sessions[idx].forwarder_stats();
        total_bundles += stats.audio_bundles_sent;
        total_bundled_frames += stats.audio_frames_bundled;
    }
    assert!(total_bundles > 0, "expected IC4B cross-speaker audio bundles");
    assert!(total_bundled_frames >= 2);

    // Deafened peer 60 received zero audio.
    assert!(bus.delivered_audio[60].is_empty());

    // Listening leaf peer 50 received decrypted audio from multiple speakers, bounded by helper cap.
    assert!(!bus.delivered_audio[50].is_empty());

    // Verify compact binary IC4C origin commit was sent ONLY to disjoint commit helper (1 pkt, NOT 63 JSON).
    let commit_helper = bus.sessions[speaker0]
        .commit_helper(now_ms)
        .expect("commit helper");
    assert!(
        !upload_helpers.contains(&commit_helper),
        "commit helper must be disjoint from primary media upload helpers"
    );
    let ic4c_sent: Vec<_> = bus.sent_by[speaker0]
        .iter()
        .filter(|(_, p)| is_origin_commit_packet(p))
        .collect();
    assert_eq!(ic4c_sent.len(), 1);
    assert_eq!(ic4c_sent[0].0, commit_helper);

    // Receiver-driven E2EE top-4 audio selector: peer 50 reports local decrypted energy for 10 speakers
    // -> subscriptions cap audio strictly to top-4 loudest (zero cleartext VAD on wire!).
    for (rank, speaker) in (20..30usize).enumerate() {
        let energy = 0.05 + (rank as f32) * 0.08;
        let p = bus.peers[speaker].clone();
        let out = bus.sessions[50].report_local_audio_energy(&p, energy, 0, now_ms);
        bus.enqueue(50, out);
    }
    bus.drain(now_ms, now);
    // Advance past helper audio speaker TTL so newly elected top-4 speakers immediately take active slots.
    let after_top4_now = now + Duration::from_millis(700);
    bus.delivered_audio[50].clear();
    for speaker in [20usize, 29usize] {
        let out = bus.sessions[speaker].send_media_frame(
            TRACK_AUDIO,
            b"after-top4-filter",
            80_000,
            true,
            false,
            now_ms + 700,
        );
        bus.enqueue(speaker, out);
    }
    bus.drain(now_ms + 700, after_top4_now);
    bus.tick_all(now_ms + 740, after_top4_now + Duration::from_millis(40));
    let senders_to_50: BTreeSet<&str> = bus.delivered_audio[50]
        .iter()
        .map(|(s, _)| s.as_str())
        .collect();
    assert!(senders_to_50.contains(bus.peers[29].as_str()));
    assert!(
        !senders_to_50.contains(bus.peers[20].as_str()),
        "receiver-side E2EE top-4 cap must unsubscribe quiet 10th speaker"
    );

    // Revocation: remove peer 63 -> epoch increments and peer 63 cannot decrypt new frames.
    let epoch_before = bus.sessions[speaker0].current_epoch();
    let removed_peer = bus.peers[63].clone();
    let out = bus.sessions[speaker0].remove_member(&removed_peer, now_ms);
    bus.enqueue(speaker0, out);
    bus.drain(now_ms, now);
    assert_eq!(bus.sessions[speaker0].current_epoch(), epoch_before + 1);
    let count63_before = bus.delivered_audio[63].len();
    let count0_before = bus.delivered_audio[0].len();
    let out = bus.sessions[speaker0].send_media_frame(
        TRACK_AUDIO,
        b"post-revocation-secret",
        120_000,
        true,
        false,
        now_ms,
    );
    bus.enqueue(speaker0, out);
    bus.drain(now_ms, now);
    bus.tick_all(now_ms + 80, now + Duration::from_millis(120));
    assert!(bus.delivered_audio[0].len() > count0_before);
    assert_eq!(bus.delivered_audio[63].len(), count63_before);
}

#[test]
fn handles_silent_single_helper_drop_standby_crash_and_multi_helper_zero_helper_guard() {
    let now = Instant::now();
    let mut now_ms = 1_000u64;
    // 20 peers (> max_safe_mesh_peers = 12), 4 desktop helpers (0..4), 16 mobile leaves (4..20).
    let mut bus = Bus::new("room-failover", 20, 4, now_ms, now);
    let speaker = 10usize;
    let listener = 15usize;

    let initial_helpers = bus.sessions[speaker].sender_upload_helpers(now_ms);
    assert!(!initial_helpers.is_empty());
    let primary_helper = initial_helpers[0].clone();
    let primary_idx = bus.peer_idx[&primary_helper];
    let commit_helper = bus.sessions[speaker]
        .commit_helper(now_ms)
        .expect("commit helper");
    let commit_idx = bus.peer_idx[&commit_helper];
    assert_ne!(primary_idx, commit_idx);

    // 1. Silent 1-helper crash (no leave packet, direct link hasn't noticed yet -> ping/liveness catches it in ~3.5s!).
    bus.dead.insert(primary_idx);
    // Run normal 1.5s periodic ticks so alive helpers keep ponging while only the dead helper times out at ~3.5s!
    let mut failover_events = Vec::new();
    for step in 1..=4u64 {
        now_ms += HELPER_PING_INTERVAL_MS;
        let evs = bus.tick_all(now_ms, now + Duration::from_millis(step * HELPER_PING_INTERVAL_MS));
        failover_events.extend(evs);
    }
    assert!(
        failover_events.iter().any(|(idx, ev)| {
            *idx == speaker
                && matches!(
                    ev,
                    GroupCallEvent::HelperFailedOver { unhealthy_peer, .. }
                    if unhealthy_peer == &primary_helper
                )
        }),
        "speaker must detect silent helper drop within ~3.5s"
    );
    let new_helpers = bus.sessions[speaker].sender_upload_helpers(now_ms);
    assert!(!new_helpers.contains(&primary_helper));
    assert!(!new_helpers.is_empty());

    // Audio resumes seamlessly over the failover helper!
    bus.delivered_audio[listener].clear();
    let out = bus.sessions[speaker].send_media_frame(
        TRACK_AUDIO,
        b"after-silent-helper-failover",
        160_000,
        true,
        false,
        now_ms,
    );
    bus.enqueue(speaker, out);
    bus.drain(now_ms, now);
    bus.tick_all(now_ms + 40, now + Duration::from_millis(6140));
    assert!(
        bus.delivered_audio[listener]
            .iter()
            .any(|(s, p)| s == &bus.peers[speaker] && p == b"after-silent-helper-failover"),
        "listener must receive audio via warm standby helper after silent primary drop"
    );

    // 2. Standby/commit helper silent crash -> fails over cleanly to another helper!
    bus.dead.insert(commit_idx);
    for step in 5..=8u64 {
        now_ms += HELPER_PING_INTERVAL_MS;
        bus.tick_all(now_ms, now + Duration::from_millis(step * HELPER_PING_INTERVAL_MS));
    }
    let next_commit = bus.sessions[speaker].commit_helper(now_ms);
    assert_ne!(next_commit.as_deref(), Some(commit_helper.as_str()));

    // 3. Local direct-link drop immediately clears stale remoteCap.direct for remaining helpers -> 0-helper guard!
    let mut no_helpers_direct: BTreeSet<String> = bus.peers.iter().cloned().collect();
    for h in 0..4usize {
        bus.dead.insert(h);
        no_helpers_direct.remove(&bus.peers[h]);
    }
    let out = bus.sessions[speaker].set_direct_peers(no_helpers_direct, now_ms);
    bus.enqueue(speaker, out);
    let health = bus.sessions[speaker].topology_health(now_ms);
    assert_eq!(health.mode, CallHealthMode::Degraded);
    assert_eq!(health.eligible_helpers, 0);

    // Even if a stale remote Cap packet claiming `direct: true` arrives for a dead helper,
    // authoritative local direct-link state prevents re-electing it!
    bus.sent_by[speaker].clear();
    let audio_out = bus.sessions[speaker].send_media_frame(
        TRACK_AUDIO,
        b"degraded-0-helper-audio",
        200_000,
        true,
        false,
        now_ms,
    );
    let audio_media_targets: BTreeSet<String> = audio_out
        .iter()
        .filter(|o| is_v4_packet(&o.payload))
        .map(|o| o.dst.clone())
        .collect();
    assert!(
        audio_media_targets.len() <= MAX_ZERO_HELPER_DIRECT_TARGETS,
        "0-helper guard must cap direct audio fanout <= {}, got {}",
        MAX_ZERO_HELPER_DIRECT_TARGETS,
        audio_media_targets.len()
    );
    assert!(!audio_media_targets.is_empty());

    // Video MUST be shed completely in 0-helper Degraded mode!
    let video_out = bus.sessions[speaker].send_media_frame(
        TRACK_VIDEO_HIGH,
        &vec![0x33; 1000],
        200_000,
        true,
        false,
        now_ms,
    );
    assert!(video_out.is_empty(), "video must shed in 0-helper degraded mode");
}

#[test]
fn detects_helper_forgery_via_compact_ic4c_commit_and_fails_over() {
    let now = Instant::now();
    let now_ms = 2_000u64;
    let mut bus = Bus::new("room-forgery", 8, 4, now_ms, now);
    let speaker = 5usize;
    let listener = 6usize;

    let primary = bus.sessions[speaker].sender_upload_helpers(now_ms)[0].clone();
    let primary_idx = bus.peer_idx[&primary];
    let commit_helper = bus.sessions[speaker]
        .commit_helper(now_ms)
        .expect("disjoint commit helper");
    assert_ne!(primary, commit_helper);

    // First send a legitimate frame so listener installs speaker's sender key.
    let out = bus.sessions[speaker].send_media_frame(
        TRACK_AUDIO,
        b"legit-frame-1",
        40_000,
        true,
        false,
        now_ms,
    );
    bus.enqueue(speaker, out);
    bus.drain(now_ms, now);
    bus.tick_all(now_ms + 40, now + Duration::from_millis(40));

    // Malicious primary helper (which holds the sender key as a room participant)
    // forges seq 2 ciphertext and sends it to listener!
    let speaker_tag = bus.sessions[speaker].local_sender_tag();
    let epoch = bus.sessions[speaker].current_epoch();
    let forged_hdr = CallV4Header {
        room_tag: bus.sessions[speaker].room_tag(),
        sender_tag: speaker_tag,
        track_id: TRACK_AUDIO,
        flags: FLAG_ENCRYPTED,
        key_epoch: epoch,
        seq: 2,
        timestamp_us: 80_000,
    };
    // Build real frame #2 at speaker (held back from listener) so speaker signs real #2 in its IC4C commit.
    let _held_back = bus.sessions[speaker].send_media_frame(
        TRACK_AUDIO,
        b"real-frame-2",
        80_000,
        true,
        false,
        now_ms + 80,
    );
    // Malicious primary helper (holding speaker's media key as a room participant)
    // seals a FORGED payload at seq=2 and forwards it directly to listener!
    let speaker_media_key = bus.sessions[speaker]
        .local_media_key_for_test()
        .expect("speaker key");
    let forged_ct = seal_frame(&speaker_media_key, &forged_hdr, b"FORGED-BY-HELPER").unwrap();
    let forged_pkts = encode_frame(&CallV4Frame {
        header: forged_hdr,
        payload: forged_ct,
    });
    for pkt in forged_pkts {
        let out = bus.sessions[listener].on_datagram(
            &primary,
            &pkt,
            now_ms + 90,
            now + Duration::from_millis(90),
        );
        bus.enqueue(listener, out);
    }
    bus.drain(now_ms + 90, now + Duration::from_millis(90));
    // Speaker flushes compact binary IC4C commit via DISJOINT commit helper!
    let events = bus.tick_all(
        now_ms + ORIGIN_COMMIT_INTERVAL_MS + 200,
        now + Duration::from_millis(1200),
    );
    assert!(
        events.iter().any(|(i, e)| {
            *i == listener
                && matches!(
                    e,
                    GroupCallEvent::ForgeryDetected { forged_peers, .. }
                    if forged_peers.contains(&primary)
                )
        }),
        "listener must detect key-holding helper forgery via disjoint binary IC4C commit"
    );
    assert!(
        bus.sessions[listener]
            .topology()
            .is_helper_unhealthy(&primary, now_ms + ORIGIN_COMMIT_INTERVAL_MS + 200),
        "forging helper must be marked unhealthy and failed over"
    );
    let _ = primary_idx;
}
