use super::*;
use nostr_double_ratchet::{GroupProtocol, OwnerPubkey};

#[test]
fn unilateral_app_keys_cannot_hijack_contact_or_self_threads_or_active_chat() {
    let owner = Keys::generate();
    let device = Keys::generate();
    let alice = Keys::generate();
    let attacker = Keys::generate();
    let (mut core, _, _dir) =
        logged_in_test_core_with_updates("unilateral-app-keys-hijack", &owner, &device);

    let owner_hex = owner.public_key().to_hex();
    let alice_hex = alice.public_key().to_hex();
    let attacker_hex = attacker.public_key().to_hex();

    let now = unix_now().get();
    let alice_roster = AppKeys::new(vec![DeviceEntry::new(alice.public_key(), now)]);
    let alice_event = alice_roster
        .get_event_at(alice.public_key(), now)
        .sign_with_keys(&alice)
        .unwrap();
    assert!(core.apply_app_keys_event(&alice_event).unwrap());

    core.ensure_thread_record(&alice_hex, 100);
    core.apply_runtime_text_message(
        alice.public_key(),
        Some(alice_hex.clone()),
        "hi from alice".to_string(),
        100,
        None,
        Some("alice-msg-1".to_string()),
        None,
    );
    core.ensure_thread_record(&owner_hex, 101);
    core.apply_runtime_text_message(
        owner.public_key(),
        Some(owner_hex.clone()),
        "note to self".to_string(),
        101,
        None,
        Some("self-msg-1".to_string()),
        None,
    );
    core.active_chat_id = Some(alice_hex.clone());
    core.screen_stack = vec![Screen::Chat {
        chat_id: alice_hex.clone(),
    }];

    // Attacker publishes a valid signed AppKeys claiming Alice's owner key
    // and the victim's own owner key as attacker devices.
    let forged_roster = AppKeys::new(vec![
        DeviceEntry::new(attacker.public_key(), now),
        DeviceEntry::new(alice.public_key(), now),
        DeviceEntry::new(owner.public_key(), now),
    ]);
    let event = forged_roster
        .get_event_at(attacker.public_key(), now)
        .sign_with_keys(&attacker)
        .unwrap();
    let _ = core.apply_app_keys_event(&event);

    assert!(
        core.threads.contains_key(&alice_hex),
        "Alice's thread must not be hijacked by attacker AppKeys"
    );
    assert!(
        core.threads.contains_key(&owner_hex),
        "Note-to-Self thread must not be hijacked by attacker AppKeys"
    );
    assert!(
        !core.threads.contains_key(&attacker_hex),
        "Attacker must not acquire victim or contact messages"
    );
    assert_eq!(core.active_chat_id.as_deref(), Some(alice_hex.as_str()));
    assert_eq!(
        core.screen_stack,
        vec![Screen::Chat {
            chat_id: alice_hex.clone(),
        }]
    );
}

#[test]
fn colliding_attacker_app_keys_cannot_break_contact_dm_or_call_attribution() {
    let owner = Keys::generate();
    let device = Keys::generate();
    let (mut core, _, _dir) =
        logged_in_test_core_with_updates("colliding-app-keys-attr", &owner, &device);

    // Ensure attacker_hex < alice_hex lexicographically so BTreeMap iteration visits attacker first.
    let (attacker, alice) = {
        let a = Keys::generate();
        let b = Keys::generate();
        if a.public_key().to_hex() < b.public_key().to_hex() {
            (a, b)
        } else {
            (b, a)
        }
    };
    let alice_device = Keys::generate();
    let now = unix_now().get();

    let alice_roster = AppKeys::new(vec![DeviceEntry::new(alice_device.public_key(), now)]);
    let attacker_roster = AppKeys::new(vec![
        DeviceEntry::new(attacker.public_key(), now),
        DeviceEntry::new(alice_device.public_key(), now),
    ]);
    core.app_keys.insert(
        alice.public_key().to_hex(),
        account_app_keys::known_app_keys_from_ndr(alice.public_key(), &alice_roster, now),
    );
    core.app_keys.insert(
        attacker.public_key().to_hex(),
        account_app_keys::known_app_keys_from_ndr(attacker.public_key(), &attacker_roster, now),
    );
    core.preferences
        .accepted_owner_pubkeys
        .push(alice.public_key().to_hex());

    // Alice's DM must still be attributed to Alice and accepted, never reattributed to attacker.
    let (rumor, rumor_id) = runtime_rumor_json(
        alice.public_key(),
        CHAT_MESSAGE_KIND,
        "authentic dm from alice",
        now,
        vec![],
    );
    assert!(core.apply_decrypted_runtime_message_with_metadata(
        alice.public_key(),
        Some(alice_device.public_key()),
        None,
        rumor,
        None,
        now,
    ));
    let thread = core
        .threads
        .get(&alice.public_key().to_hex())
        .expect("Alice's thread should receive her message");
    assert!(thread.messages.iter().any(|m| m.id == rumor_id));
    assert!(!core.threads.contains_key(&attacker.public_key().to_hex()));

    // Alice's call authorization must still succeed despite attacker's colliding AppKeys.
    assert!(core.call_owner_authorizes_device(
        &alice.public_key().to_hex(),
        &alice_device.public_key().to_hex()
    ));
}

#[test]
fn non_member_dm_l_tag_cannot_inject_into_group_or_bypass_push_request_policy() {
    let owner = Keys::generate();
    let device = Keys::generate();
    let member = Keys::generate();
    let stranger = Keys::generate();
    let (mut core, _, dir) = logged_in_test_core_with_updates("non-member-l-tag", &owner, &device);
    core.app_store.bind_account(owner.public_key()).unwrap();
    core.preferences.accept_unknown_direct_messages = false;

    let group_id = "private-group-123".to_string();
    let chat_id = group_chat_id(&group_id);
    let now = unix_now().get();
    core.groups.insert(
        group_id.clone(),
        GroupSnapshot {
            group_id: group_id.clone(),
            protocol: GroupProtocol::sender_key_v1(),
            name: "Secret Team".to_string(),
            about: None,
            picture: None,
            created_by: OwnerPubkey::from_bytes(owner.public_key().to_bytes()),
            members: vec![
                OwnerPubkey::from_bytes(owner.public_key().to_bytes()),
                OwnerPubkey::from_bytes(member.public_key().to_bytes()),
            ],
            admins: vec![OwnerPubkey::from_bytes(owner.public_key().to_bytes())],
            revision: 1,
            created_at: NdrUnixSeconds(now),
            updated_at: NdrUnixSeconds(now),
        },
    );
    core.persist_best_effort_inner();

    // Non-member sends a 1:1 DM rumor tagged with ["l", group_id].
    let (forged_msg, _) = runtime_rumor_json(
        stranger.public_key(),
        CHAT_MESSAGE_KIND,
        "injected into group",
        now,
        vec![vec!["l".into(), group_id.clone()]],
    );
    assert!(core.apply_decrypted_runtime_message_with_metadata(
        stranger.public_key(),
        Some(stranger.public_key()),
        None,
        forged_msg,
        None,
        now,
    ));
    assert!(
        !core.threads.contains_key(&chat_id),
        "non-member must not inject messages into group timeline"
    );

    // Non-member sends typing/receipt for unknown group -> must be dropped without creating thread.
    let (forged_unknown, _) = runtime_rumor_json(
        stranger.public_key(),
        CHAT_MESSAGE_KIND,
        "probe unknown group",
        now,
        vec![vec!["l".into(), "unknown-group-999".into()]],
    );
    assert!(core.apply_decrypted_runtime_message_with_metadata(
        stranger.public_key(),
        Some(stranger.public_key()),
        None,
        forged_unknown,
        None,
        now,
    ));
    assert!(!core
        .threads
        .contains_key(&group_chat_id("unknown-group-999")));

    // Verify mobile push decryption suppresses both forged known-group and unknown-group
    // notifications from an unaccepted stranger when requests are disabled.
    let invite = core
        .protocol_engine
        .as_ref()
        .unwrap()
        .local_invite()
        .unwrap();
    let (mut session, response) = invite
        .accept_with_owner(
            stranger.public_key(),
            stranger.secret_key().to_secret_bytes(),
            Some(stranger.public_key().to_hex()),
            Some(stranger.public_key()),
        )
        .unwrap();
    core.protocol_engine
        .as_mut()
        .unwrap()
        .observe_invite_response_event(&invite_response_event(&response).unwrap())
        .unwrap();
    core.persist_best_effort_inner();

    for target_group in [group_id.as_str(), "unknown-group-999"] {
        let (rumor, _) = runtime_rumor_json(
            stranger.public_key(),
            CHAT_MESSAGE_KIND,
            "spam via l tag",
            now,
            vec![vec!["l".into(), target_group.to_string()]],
        );
        let plan = session
            .plan_send(rumor.as_bytes(), NdrUnixSeconds(now))
            .unwrap();
        let event = message_event(&session.apply_send(plan).envelope).unwrap();
        let payload = serde_json::json!({"event": event}).to_string();
        let resolution = decrypt_mobile_push_notification(
            dir.path().to_string_lossy().into_owned(),
            owner.public_key().to_hex(),
            device.secret_key().to_secret_hex(),
            payload,
        );
        assert!(
            !resolution.should_show,
            "stranger DM with l-tag {target_group} must be suppressed in push notifications: {resolution:?}"
        );
    }
}

#[test]
fn unsigned_device_sync_snapshot_cannot_inject_rogue_device_or_future_timestamp_lockout() {
    let owner = Keys::generate();
    let local = Keys::generate();
    let sibling = Keys::generate();
    let rogue = Keys::generate();
    let (mut core, _, _dir) =
        logged_in_test_core_with_updates("unsigned-snapshot-rogue", &owner, &local);
    configure_test_device_sync_profile(&mut core, &owner, &local, &sibling, None);
    let owner_hex = owner.public_key().to_hex();
    let before = core.app_keys[&owner_hex].clone();
    let now = unix_now().get();

    // 1. Rogue device injection attempt at valid timestamp.
    let inject_packet = serde_json::json!({
        "v": 1,
        "type": "snapshot",
        "rosterAt": before.created_at_secs,
        "appKeys": [{
            "ownerPubkey": owner_hex,
            "createdAt": now,
            "devices": [
                {"identityPubkey": local.public_key().to_hex(), "createdAt": 1},
                {"identityPubkey": sibling.public_key().to_hex(), "createdAt": 1},
                {"identityPubkey": rogue.public_key().to_hex(), "createdAt": now}
            ]
        }]
    });
    core.handle_device_sync_packet(
        &sibling.public_key().to_hex(),
        DEVICE_SYNC_PORT,
        &serde_json::to_vec(&inject_packet).unwrap(),
    );
    assert!(
        !core.app_keys[&owner_hex]
            .devices
            .iter()
            .any(|d| d.identity_pubkey_hex == rogue.public_key().to_hex()),
        "unsigned device sync snapshot must never add a new device to local_owner roster"
    );

    // 2. Far-future timestamp lockout attempt (u64::MAX).
    let lockout_packet = serde_json::json!({
        "v": 1,
        "type": "snapshot",
        "rosterAt": before.created_at_secs,
        "appKeys": [{
            "ownerPubkey": owner_hex,
            "createdAt": u64::MAX,
            "devices": [
                {"identityPubkey": local.public_key().to_hex(), "createdAt": 1}
            ]
        }]
    });
    core.handle_device_sync_packet(
        &sibling.public_key().to_hex(),
        DEVICE_SYNC_PORT,
        &serde_json::to_vec(&lockout_packet).unwrap(),
    );
    assert!(
        core.app_keys[&owner_hex].created_at_secs <= now.saturating_add(300),
        "far-future unsigned snapshot timestamp must be rejected"
    );
}

#[test]
fn logout_wipes_fts5_request_arrivals_recent_peers_direct_files_and_memory() {
    let owner = Keys::generate();
    let device = Keys::generate();
    let peer = Keys::generate();
    let (mut core, _, dir) = logged_in_test_core_with_updates("logout-hygiene", &owner, &device);
    let peer_hex = peer.public_key().to_hex();
    let now = unix_now().get();

    core.apply_runtime_text_message(
        peer.public_key(),
        Some(peer_hex.clone()),
        "ultra secret passphrase zebra99".to_string(),
        now,
        None,
        Some("secret-msg-1".to_string()),
        None,
    );
    core.group_pictures
        .insert("g1".into(), "https://example.com/pic.png".into());
    core.push_debug_log("test.event", format!("peer={peer_hex}"));
    core.persist_best_effort_inner();

    let recent_peers_path = dir.path().join("fips-recent-peers.json");
    std::fs::write(&recent_peers_path, b"{\"peers\":[\"npub1secret\"]}").unwrap();
    let direct_files_dir = dir.path().join("direct-files").join("tx1").join("send");
    std::fs::create_dir_all(&direct_files_dir).unwrap();
    std::fs::write(direct_files_dir.join("1-secret.txt"), b"sensitive payload").unwrap();

    // Seed message_request_arrivals row directly to verify TABLES_TO_CLEAR wipes it.
    core.app_store
        .shared()
        .lock()
        .unwrap()
        .execute(
            "INSERT OR REPLACE INTO message_request_arrivals(chat_id, received_at_ms) VALUES (?1, ?2)",
            rusqlite::params![&peer_hex, now as i64 * 1000],
        )
        .unwrap();

    core.logout();

    assert!(
        core.debug_log.is_empty(),
        "debug_log must be cleared on logout"
    );
    assert!(
        core.group_pictures.is_empty(),
        "group_pictures must be cleared on logout"
    );
    assert!(
        !recent_peers_path.exists(),
        "fips-recent-peers.json must be removed on logout"
    );
    assert!(
        !dir.path().join("direct-files").exists(),
        "direct-files staging directory must be removed on logout"
    );

    let conn = core.app_store.shared();
    let guard = conn.lock().unwrap();
    let arrival_count: i64 = guard
        .query_row("SELECT COUNT(*) FROM message_request_arrivals", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(
        arrival_count, 0,
        "message_request_arrivals must be empty after logout"
    );
    let fts_count: i64 = guard
        .query_row("SELECT COUNT(*) FROM messages_fts", [], |row| row.get(0))
        .unwrap();
    assert_eq!(fts_count, 0, "messages_fts must be empty after logout");
    drop(guard);

    // Raw DB bytes must not retain the deleted secret token after VACUUM + WAL truncate.
    let db_bytes = std::fs::read(dir.path().join(storage::CORE_DB_FILENAME)).unwrap();
    assert!(
        !db_bytes.windows(b"zebra99".len()).any(|w| w == b"zebra99"),
        "deleted message tokens must not survive in sqlite file after logout"
    );
}

#[test]
fn group_picture_url_attachments_direct_files_image_proxy_push_url_and_v4_hardening() {
    // 1. group_picture_url blocks UNC and file:// paths.
    let owner = Keys::generate();
    let device = Keys::generate();
    let (core, _, _dir) = logged_in_test_core_with_updates("url-sanitization", &owner, &device);
    let make_group = |picture: Option<&str>| GroupSnapshot {
        group_id: "g".into(),
        protocol: GroupProtocol::sender_key_v1(),
        name: "G".into(),
        about: None,
        picture: picture.map(str::to_string),
        created_by: OwnerPubkey::from_bytes(owner.public_key().to_bytes()),
        members: vec![OwnerPubkey::from_bytes(owner.public_key().to_bytes())],
        admins: vec![OwnerPubkey::from_bytes(owner.public_key().to_bytes())],
        revision: 1,
        created_at: NdrUnixSeconds(1),
        updated_at: NdrUnixSeconds(1),
    };
    assert_eq!(
        core.group_picture_url(&make_group(Some(r"\\attacker.example\share\x.png"))),
        None
    );
    assert_eq!(
        core.group_picture_url(&make_group(Some("file:///etc/passwd"))),
        None
    );
    assert_eq!(
        core.group_picture_url(&make_group(Some("https://example.com/pic.png"))),
        Some("https://example.com/pic.png".to_string())
    );

    // 2. Attachment filenames strip traversal, NUL, and Unicode bidi overrides.
    let nhash = "nhash1qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqq000000";
    let (_, attachments) = attachments::extract_message_attachments(&format!(
        "htree://{nhash}/..%2F..%2Fevil%00%E2%80%AEfdp.exe"
    ));
    assert_eq!(attachments.len(), 1);
    assert!(!attachments[0].filename.contains('/'));
    assert!(!attachments[0].filename.contains('\0'));
    assert!(!attachments[0].filename.contains('\u{202E}'));

    // 3. Direct file validation rejects bidi override characters.
    assert!(!crate::direct_files::valid_filename(
        "invoice\u{202E}fdp.exe"
    ));
    assert!(crate::direct_files::valid_filename("invoice.pdf"));

    // 4. Image proxy rejects SSRF targets (cloud metadata, RFC1918, localhost).
    let prefs = PreferencesSnapshot::default();
    for bad in [
        "http://169.254.169.254/latest/meta-data/",
        "http://127.0.0.1:8080/secret.png",
        "http://localhost/admin",
        "http://10.0.0.1/internal.png",
        "http://192.168.1.1/router.png",
        "http://[::1]/local.png",
    ] {
        assert!(
            crate::image_proxy::image_load_urls(bad, &prefs, Some(64), Some(64), true).is_empty(),
            "image proxy must block SSRF target {bad}"
        );
    }

    // 5. Mobile push server URL rejects non-loopback cleartext http://.
    assert!(
        !mobile_push::subscriptions::is_allowed_mobile_push_base_url(
            "http://notifications.example.com"
        )
    );
    assert!(mobile_push::subscriptions::is_allowed_mobile_push_base_url(
        "https://notifications.iris.to"
    ));
    assert!(mobile_push::subscriptions::is_allowed_mobile_push_base_url(
        "http://127.0.0.1:8080"
    ));

    // 6. calls/v4 hardening: non-ASCII 64/66-byte peer string must not panic,
    // and OriginCommitVerifier rejects malformed delimiter-injected hash_hex.
    let non_ascii_64 = "é".repeat(32); // 64 UTF-8 bytes
    assert_eq!(non_ascii_64.len(), 64);
    assert_eq!(
        crate::call_v4::wire::sender_tag_from_peer(&non_ascii_64),
        None
    );
    let non_ascii_66 = "é".repeat(33); // 66 UTF-8 bytes
    assert_eq!(non_ascii_66.len(), 66);
    assert_eq!(
        crate::call_v4::wire::sender_tag_from_peer(&non_ascii_66),
        None
    );

    let mut verifier = crate::call_v4::crypto::OriginCommitVerifier::new([7u8; 8]);
    let sender = Keys::generate();
    verifier.register_sender(1, &sender.public_key().to_bytes());
    let bad_commit = crate::call_v4::crypto::OriginCommitMessage {
        sender_tag: 1,
        entries: vec![crate::call_v4::crypto::OriginCommitEntry {
            track_id: 1,
            key_epoch: 1,
            seq: 1,
            hash_hex: "00:11;22".to_string(),
        }],
        sig_hex: "00".repeat(64),
    };
    let result = verifier.verify_commit(&bad_commit);
    assert!(!result.ok && result.invalid_signature);
}
