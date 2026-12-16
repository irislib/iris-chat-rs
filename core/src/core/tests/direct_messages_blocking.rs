use super::*;

#[test]
fn blocking_a_peer_preserves_the_chat_but_removes_subscriptions() {
    let owner = Keys::generate();
    let device = Keys::generate();
    let sender = Keys::generate();
    let mut core = logged_in_test_core("block-drops-from-subs", &owner, &device);

    let (content, _) = runtime_rumor_json(
        sender.public_key(),
        CHAT_MESSAGE_KIND,
        "hi",
        1_777_159_493,
        Vec::new(),
    );
    core.apply_decrypted_runtime_message(sender.public_key(), None, content, Some("e".repeat(64)));
    let peer_hex = sender.public_key().to_hex();
    core.rebuild_state();
    assert!(
        core.state
            .chat_list
            .iter()
            .any(|chat| chat.chat_id == peer_hex),
        "fresh stranger thread is visible before blocking"
    );

    let revision_before_block = core.user_discovery_revision;
    core.handle_action(AppAction::SetUserBlocked {
        owner_pubkey_hex: peer_hex.clone(),
        blocked: true,
    });
    assert!(core.user_discovery_revision > revision_before_block);

    assert!(
        core.state
            .chat_list
            .iter()
            .any(|chat| chat.chat_id == peer_hex),
        "blocking must retain the existing chat in the list"
    );
    assert!(
        !core.subscribable_message_author_hexes().contains(&peer_hex),
        "blocked peer must never be in the subscribable author set"
    );
    let push = core.build_mobile_push_sync_snapshot();
    assert!(
        !push.message_author_pubkeys.contains(&peer_hex),
        "blocked peer must be dropped from the mobile push sub"
    );

    let blocked_revision = core.user_discovery_revision;
    core.handle_action(AppAction::SetUserBlocked {
        owner_pubkey_hex: peer_hex.clone(),
        blocked: true,
    });
    assert_eq!(core.user_discovery_revision, blocked_revision);

    core.handle_action(AppAction::SetUserBlocked {
        owner_pubkey_hex: peer_hex.clone(),
        blocked: false,
    });
    assert!(core.user_discovery_revision > blocked_revision);
    assert!(core
        .state
        .chat_list
        .iter()
        .any(|chat| chat.chat_id == peer_hex));
    assert_eq!(core.threads[&peer_hex].messages.len(), 1);
    assert!(!core.chat_deletions.contains_key(&peer_hex));
}

#[test]
fn blocked_peer_subsequent_message_is_dropped_at_ingest() {
    let owner = Keys::generate();
    let device = Keys::generate();
    let sender = Keys::generate();
    let mut core = logged_in_test_core("block-ingest-guard", &owner, &device);

    core.handle_action(AppAction::SetUserBlocked {
        owner_pubkey_hex: sender.public_key().to_hex(),
        blocked: true,
    });

    let (content, _) = runtime_rumor_json(
        sender.public_key(),
        CHAT_MESSAGE_KIND,
        "still pestering you",
        1_777_159_493,
        Vec::new(),
    );
    core.apply_decrypted_runtime_message(sender.public_key(), None, content, Some("f".repeat(64)));

    assert!(
        !core.threads.contains_key(&sender.public_key().to_hex()),
        "blocked peer's message must not create or grow a thread"
    );
}

#[test]
fn late_block_hides_post_block_direct_message_restores_sort_order_and_clears_unread() {
    let owner = Keys::generate();
    let device = Keys::generate();
    let blocked_peer = Keys::generate();
    let other_peer = Keys::generate();
    let blocked_hex = blocked_peer.public_key().to_hex();
    let other_hex = other_peer.public_key().to_hex();
    let (mut core, _, dir) =
        logged_in_test_core_with_updates("late-block-direct-sort", &owner, &device);
    core.app_store.bind_account(owner.public_key()).unwrap();

    // Spam arrives on day 1 (t=100), other friend messages on day 2 (t=200),
    // spammer messages again on day 4 (t=400) before this device receives the
    // day-1 block event (blockedSince=150).
    core.push_incoming_message_from(
        &blocked_hex,
        Some("spam-before".into()),
        "initial spam".into(),
        100,
        None,
        None,
        Some(blocked_hex.clone()),
        None,
    );
    core.push_incoming_message_from(
        &other_hex,
        Some("friend-msg".into()),
        "hey from friend".into(),
        200,
        None,
        None,
        Some(other_hex.clone()),
        None,
    );
    core.push_incoming_message_from(
        &blocked_hex,
        Some("spam-after".into()),
        "waiting for your response".into(),
        400,
        None,
        None,
        Some(blocked_hex.clone()),
        None,
    );
    core.rebuild_persist_and_emit_state();
    assert_eq!(core.state.chat_list[0].chat_id, blocked_hex);

    // Late block syncs with blockedSince=150: day-4 message must vanish from
    // preview, sort order must drop below the day-2 friend, unread must clear,
    // and desktop notifications must never fire for blocked direct chats.
    assert!(core.apply_private_block_event(signed_block_transition(
        &owner,
        &device,
        &blocked_hex,
        1,
        150,
        150,
        true
    )));
    core.rebuild_persist_and_emit_state();

    assert_eq!(core.state.chat_list[0].chat_id, other_hex);
    assert_eq!(core.state.chat_list[1].chat_id, blocked_hex);
    assert_eq!(
        core.state.chat_list[1].last_message_id.as_deref(),
        Some("spam-before")
    );
    assert_eq!(core.state.chat_list[1].last_message_at_secs, Some(100));
    assert_eq!(core.state.chat_list[1].unread_count, 0);

    // Even if a synthetic unread bump existed on a blocked chat, notifications suppress it.
    let mut bumped = core.state.chat_list.clone();
    bumped[1].unread_count = 1;
    let notices = crate::core::notifications::decide_notifications(
        &core.state.chat_list,
        &bumped,
        &core.state.preferences,
        false,
        None,
    );
    assert!(notices.is_empty());

    // Cold restart with inactive blocked thread hydrates the newest visible pre-block preview.
    core.persist_best_effort_inner();
    drop(core);
    let mut restarted =
        restart_block_history_core(&owner, &device, dir.path().to_string_lossy().into_owned());
    restarted.restore_device_sync_record_projection().unwrap();
    restarted.rebuild_state();
    assert_eq!(restarted.state.chat_list[0].chat_id, other_hex);
    assert_eq!(restarted.state.chat_list[1].chat_id, blocked_hex);
    assert_eq!(
        restarted.state.chat_list[1].last_message_id.as_deref(),
        Some("spam-before")
    );
}

#[test]
fn alias_migration_into_blocked_owner_hides_post_block_messages_and_same_second_block_keeps_prior()
{
    let owner = Keys::generate();
    let device = Keys::generate();
    let peer = Keys::generate();
    let peer_device = Keys::generate();
    let peer_hex = peer.public_key().to_hex();
    let peer_device_hex = peer_device.public_key().to_hex();
    let (mut core, _, _dir) =
        logged_in_test_core_with_updates("alias-blocked-owner", &owner, &device);
    core.app_store.bind_account(owner.public_key()).unwrap();

    // User blocks peer at t=100, while an unresolved device-alias thread had
    // messages from t=50 (pre-block) and t=150 (post-block).
    assert!(core.apply_private_block_event(signed_block_transition(
        &owner, &device, &peer_hex, 1, 100, 100, true
    )));
    core.push_incoming_message_from(
        &peer_device_hex,
        Some("alias-old".into()),
        "before block".into(),
        50,
        None,
        None,
        Some(peer_device_hex.clone()),
        None,
    );
    core.push_incoming_message_from(
        &peer_device_hex,
        Some("alias-new".into()),
        "after block".into(),
        150,
        None,
        None,
        Some(peer_device_hex.clone()),
        None,
    );
    assert!(core.migrate_direct_thread_alias(&peer_device_hex, &peer_hex));
    core.active_chat_id = Some(peer_hex.clone());
    core.rebuild_persist_and_emit_state();

    let visible_ids = core
        .state
        .current_chat
        .as_ref()
        .unwrap()
        .messages
        .iter()
        .map(|m| m.id.as_str())
        .collect::<Vec<_>>();
    assert_eq!(visible_ids, ["alias-old"]);
    let list_entry = core
        .state
        .chat_list
        .iter()
        .find(|item| item.chat_id == peer_hex)
        .unwrap();
    assert_eq!(list_entry.unread_count, 0);
    assert_eq!(list_entry.last_message_id.as_deref(), Some("alias-old"));

    // Even a pre-existing direct-chat row whose stored author_owner_pubkey_hex
    // still carries a stale device key is hidden across projection, DB pages, and FTS.
    let stale_device_hex = Keys::generate().public_key().to_hex();
    core.push_incoming_message_from(
        &peer_hex,
        Some("stale-device-author".into()),
        "staledeviceneedle".into(),
        175,
        None,
        None,
        Some(stale_device_hex),
        None,
    );
    core.rebuild_persist_and_emit_state();
    assert_eq!(
        core.state
            .current_chat
            .as_ref()
            .unwrap()
            .messages
            .iter()
            .map(|m| m.id.as_str())
            .collect::<Vec<_>>(),
        ["alias-old"]
    );
    assert!(core
        .app_store
        .search_messages_fts("staledeviceneedle", Some(&peer_hex), 10)
        .unwrap()
        .is_empty());
    let mut page_state = core.state.clone();
    page_state.current_chat = None;
    let db = core.app_store.shared();
    let recent_page =
        crate::core::chat_snapshot_from_state_and_db(&page_state, Some(&db), &peer_hex, 10)
            .unwrap();
    assert_eq!(
        recent_page
            .messages
            .iter()
            .map(|m| m.id.as_str())
            .collect::<Vec<_>>(),
        ["alias-old"]
    );

    // Local same-second block preserves a message already received in that second
    // while immediately dropping any subsequent backdated live message.
    let second_peer = Keys::generate();
    let second_hex = second_peer.public_key().to_hex();
    let now = unix_now().get();
    core.push_incoming_message_from(
        &second_hex,
        Some("same-sec-existing".into()),
        "seen before blocking".into(),
        now,
        None,
        None,
        Some(second_hex.clone()),
        None,
    );
    core.set_user_blocked(&second_hex, true);
    core.active_chat_id = Some(second_hex.clone());
    core.rebuild_state();
    assert_eq!(
        core.state
            .current_chat
            .as_ref()
            .unwrap()
            .messages
            .iter()
            .map(|m| m.id.as_str())
            .collect::<Vec<_>>(),
        ["same-sec-existing"]
    );
    let (backdated, _) = runtime_rumor_json(
        second_peer.public_key(),
        CHAT_MESSAGE_KIND,
        "backdated after block",
        now.saturating_sub(60),
        Vec::new(),
    );
    core.apply_decrypted_runtime_message(second_peer.public_key(), None, backdated, None);
    core.rebuild_state();
    assert_eq!(
        core.state
            .current_chat
            .as_ref()
            .unwrap()
            .messages
            .iter()
            .map(|m| m.id.as_str())
            .collect::<Vec<_>>(),
        ["same-sec-existing"]
    );
}
