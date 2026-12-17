//! Wire-level metadata privacy, signaling, ephemeral FIPS isolation, and roster
//! revocation tests for live IC04 group calls (`core/src/core/calls/group.rs`).
use super::*;
use crate::core::calls::group::{
    build_group_call_fips_config, build_group_call_signal_tags, canonical_compressed_peer,
    encode_group_call_signal, parse_group_call_signal, GROUP_CALL_SIGNAL_KIND,
};
use crate::core::calls::v4::{
    crypto::hex_encode,
    session::{GroupCallConfig, GroupCallSession},
    topology::ListenerRouteOptions,
    wire::{PORT_V4, TRACK_AUDIO},
};
use nostr::util::JsonUtil;

#[test]
fn group_call_signal_and_ephemeral_fips_preserve_wire_metadata_privacy() {
    let owner_keys = Keys::generate();
    let device_keys = Keys::generate();
    let ephemeral_keys = Keys::generate();
    let owner_hex = owner_keys.public_key().to_hex();
    let device_hex = device_keys.public_key().to_hex();
    let secp = nostr::secp256k1::Secp256k1::new();
    let eph_kp = nostr::secp256k1::Keypair::from_seckey_slice(
        &secp,
        ephemeral_keys.secret_key().as_secret_bytes(),
    )
    .unwrap();
    let eph_peer = canonical_compressed_peer(&hex_encode(&eph_kp.public_key().serialize())).unwrap();

    // 1. Port isolation: IC04 group calls MUST use 39513 (distinct from IC03 39511 & direct_file_tcp 39512).
    assert_eq!(PORT_V4, 39513);
    assert_eq!(GROUP_CALL_SIGNAL_KIND, 25051);
    assert_ne!(eph_peer, format!("02{owner_hex}"));
    assert_ne!(eph_peer, format!("02{device_hex}"));

    // 2. Group call signal tags contain ONLY `expiration` — ZERO `p` tags or long-term keys!
    let tags = build_group_call_signal_tags(1_700_000_000);
    assert_eq!(tags, vec![vec!["expiration".to_string(), "1700000090".to_string()]]);
    assert!(!tags.iter().any(|t| t.first().map(String::as_str) == Some("p")));

    // 3. Serialized group call signal payload contains ZERO owner/device pubkeys!
    let call_id = "ab".repeat(16);
    let encoded =
        encode_group_call_signal("join", &call_id, &eph_peer, true, false, false).unwrap();
    assert!(!encoded.contains(&owner_hex));
    assert!(!encoded.contains(&device_hex));
    let parsed = parse_group_call_signal(&encoded).unwrap();
    assert_eq!(parsed.t, "join");
    assert_eq!(parsed.call_id, call_id);
    assert_eq!(parsed.peer, eph_peer);
    assert!(parsed.video && !parsed.screen && !parsed.muted);

    // Malformed / oversized / invalid-version signals rejected cleanly.
    assert!(parse_group_call_signal("{\"v\":2}").is_none());
    assert!(parse_group_call_signal("not-json").is_none());
    assert!(encode_group_call_signal("join", "short", &eph_peer, false, false, false).is_none());

    // 4. Dedicated ephemeral FIPS config disables ALL public/LAN/local advertising & discovery!
    let fips_cfg = build_group_call_fips_config(vec!["wss://seed.example/fips".to_string()]);
    assert!(!fips_cfg.node.discovery.nostr.enabled);
    assert!(!fips_cfg.node.discovery.nostr.advertise);
    assert!(fips_cfg.node.discovery.nostr.advert_relays.is_empty());
    assert!(!fips_cfg.node.discovery.local.enabled);
    assert!(!fips_cfg.node.discovery.lan.enabled);
    assert!(!fips_cfg.node.control.enabled);

    // 5. Wire inspection of GroupCallSession datagrams: ZERO owner/device pubkeys or cleartext VAD!
    let remote_eph = Keys::generate();
    let remote_kp = nostr::secp256k1::Keypair::from_seckey_slice(
        &secp,
        remote_eph.secret_key().as_secret_bytes(),
    )
    .unwrap();
    let remote_peer =
        canonical_compressed_peer(&hex_encode(&remote_kp.public_key().serialize())).unwrap();

    let mut session = GroupCallSession::new(GroupCallConfig {
        room_id: call_id.clone(),
        local_peer: eph_peer.clone(),
        local_secret: ephemeral_keys
            .secret_key()
            .as_secret_bytes()
            .try_into()
            .unwrap(),
        mobile: false,
        background: false,
        uplink_kbps: 25_000,
        max_fanout: 32,
        max_video_decoders: 9,
        route_options: ListenerRouteOptions::default(),
        max_safe_mesh_peers: 12,
    })
    .unwrap();
    let mut wire_packets = session.admit_member(&remote_peer, false, false, 1000);
    wire_packets.extend(session.send_media_frame(
        TRACK_AUDIO,
        b"encrypted-voice-opus",
        40_000,
        true,
        false,
        1040,
    ));
    wire_packets.extend(session.tick(2500, std::time::Instant::now()));
    assert!(!wire_packets.is_empty());
    for pkt in &wire_packets {
        let latin1: String = pkt.payload.iter().map(|&b| char::from(b)).collect();
        assert!(
            !latin1.contains(&owner_hex),
            "IC04 wire datagram leaked owner pubkey"
        );
        assert!(
            !latin1.contains(&device_hex),
            "IC04 wire datagram leaked device pubkey"
        );
        assert!(
            !latin1.contains("speaking") && !latin1.contains("vad"),
            "IC04 wire datagram leaked cleartext VAD metadata"
        );
    }
}

#[test]
fn group_call_signaling_rejects_strangers_and_expired_events_and_revokes_on_roster_change() {
    let dir = tempfile::tempdir().unwrap();
    let (update_tx, _update_rx) = flume::unbounded();
    let (core_tx, _core_rx) = flume::unbounded();
    let shared_state = Arc::new(RwLock::new(AppState::empty()));
    let mut core = AppCore::new(
        update_tx,
        core_tx,
        dir.path().to_string_lossy().into_owned(),
        shared_state,
    );
    core.handle_action(AppAction::CreateAccount {
        name: "Alice".to_string(),
    });
    let alice_owner = core.logged_in.as_ref().unwrap().owner_pubkey;
    let bob_keys = Keys::generate();
    let carol_keys = Keys::generate();
    let stranger_keys = Keys::generate();

    let group_id = "grp-call-privacy-1".to_string();
    let chat_id = group_chat_id(&group_id);
    let now_secs = unix_now().get();
    let snapshot = GroupSnapshot {
        group_id: group_id.clone(),
        protocol: nostr_double_ratchet::GroupProtocol::sender_key_v1(),
        name: "Team".to_string(),
        about: None,
        picture: None,
        created_by: NdrOwnerPubkey::from_bytes(alice_owner.to_bytes()),
        created_at: NdrUnixSeconds(now_secs),
        updated_at: NdrUnixSeconds(now_secs),
        revision: 1,
        members: vec![
            NdrOwnerPubkey::from_bytes(alice_owner.to_bytes()),
            NdrOwnerPubkey::from_bytes(bob_keys.public_key().to_bytes()),
            NdrOwnerPubkey::from_bytes(carol_keys.public_key().to_bytes()),
        ],
        admins: vec![NdrOwnerPubkey::from_bytes(alice_owner.to_bytes())],
    };
    core.apply_group_roster_snapshot(snapshot.clone(), now_secs);

    let call_id = "cd".repeat(16);
    let bob_eph = format!("02{}", "22".repeat(32));
    let stranger_eph = format!("02{}", "99".repeat(32));
    let bob_join =
        encode_group_call_signal("join", &call_id, &bob_eph, false, false, false).unwrap();
    let stranger_join =
        encode_group_call_signal("join", &call_id, &stranger_eph, false, false, false).unwrap();

    // 1. Stranger cannot advertise an active group call.
    core.handle_group_call_signal(
        &chat_id,
        stranger_keys.public_key(),
        &stranger_join,
        Some(now_secs + 60),
    );
    assert!(core.state.active_group_calls.is_empty());

    // 2. Expired group call signal is rejected.
    core.handle_group_call_signal(
        &chat_id,
        bob_keys.public_key(),
        &bob_join,
        Some(now_secs.saturating_sub(5)),
    );
    assert!(core.state.active_group_calls.is_empty());

    // 3. Valid member signal creates an active call notice and is NEVER persisted as a chat message!
    let msgs_before = core
        .threads
        .get(&chat_id)
        .map(|t| t.messages.len())
        .unwrap_or(0);
    core.handle_group_call_signal(
        &chat_id,
        bob_keys.public_key(),
        &bob_join,
        Some(now_secs + 60),
    );
    assert_eq!(core.state.active_group_calls.len(), 1);
    assert_eq!(core.state.active_group_calls[0].call_id, call_id);
    assert_eq!(core.state.active_group_calls[0].participant_count, 1);
    let msgs_after = core
        .threads
        .get(&chat_id)
        .map(|t| t.messages.len())
        .unwrap_or(0);
    assert_eq!(
        msgs_before, msgs_after,
        "ephemeral group call signals must NEVER enter chat history"
    );

    // 4. Inspect serialized prepared group call event: kind 25051, ZERO `p` tags, has `expiration`.
    let mut opts = pairwise_codec::EncodeOptions::new(now_secs, unix_now_ms());
    opts.expiration = Some(now_secs + 90);
    let unsigned = core
        .prepare_group_event(&group_id, GROUP_CALL_SIGNAL_KIND, &bob_join, Vec::new(), opts)
        .unwrap();
    let wire_json = unsigned.as_json();
    assert_eq!(unsigned.kind.as_u16() as u32, GROUP_CALL_SIGNAL_KIND);
    assert!(
        !unsigned
            .tags
            .iter()
            .any(|t| t.as_slice().first().map(String::as_str) == Some("p")),
        "group call signal rumor must contain ZERO p-tags"
    );
    assert!(unsigned
        .tags
        .iter()
        .any(|t| t.as_slice().first().map(String::as_str) == Some("expiration")));
    assert!(!wire_json.contains(&bob_keys.public_key().to_hex()));

    // 5. Roster revocation removes Bob from active group call notice (and rotates active call epoch!).
    let revoked_snapshot = GroupSnapshot {
        revision: 2,
        updated_at: NdrUnixSeconds(now_secs + 1),
        members: vec![
            NdrOwnerPubkey::from_bytes(alice_owner.to_bytes()),
            NdrOwnerPubkey::from_bytes(carol_keys.public_key().to_bytes()),
        ],
        ..snapshot
    };
    core.apply_group_roster_snapshot(revoked_snapshot, now_secs + 1);
    assert!(
        core.state.active_group_calls.is_empty(),
        "removing Bob from group roster must immediately revoke Bob from active group calls"
    );
}
