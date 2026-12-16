// Exercise preparation, upload completion, projection, and admission through
// production code. Only the external upload acknowledgement is supplied here.

use super::*;

pub(super) fn publish_personal_invite_for_test(core: &mut AppCore) {
    publish_issued_invite_for_test(core, None, None, None);
}

fn publish_issued_invite_for_test(
    core: &mut AppCore,
    group: Option<&str>,
    limit: Option<u32>,
    expires: Option<u64>,
) -> (String, crate::core::issued_invites::IssuedInvite) {
    let (key, issued) = core.prepare_issued_invite(group, limit, expires).unwrap();
    core.ensure_local_app_keys_for_public_invite();
    let login = core.logged_in.as_ref().unwrap();
    let owner = login.owner_pubkey.to_hex();
    let device = login.device_keys.public_key().to_hex();
    let request = uuid::Uuid::new_v4().to_string();
    core.pending_invite_upload = Some((request.clone(), key.clone()));
    core.finish_invite_upload(request, owner, device, Ok(issued.url));
    assert!(core.state.toast.is_none(), "{:?}", core.state.toast);
    (key.clone(), core.issued_invites[&key].clone())
}

#[test]
fn native_private_invite_publication_is_acknowledged_private_and_account_scoped() {
    let owner = Keys::generate();
    let device = Keys::generate();
    let mut core = logged_in_test_core("native-invite-publish", &owner, &device);
    let (key, issued) = core.prepare_issued_invite(None, None, None).unwrap();
    assert!(core.build_public_invite_snapshot().is_none());
    let (reference, ciphertext) = crate::invite_record::encode_record(&issued.record).unwrap();
    assert_eq!(issued.url, format!("https://chat.iris.to/#/{reference}"));
    let decoded = crate::invite_record::decode_record(&reference, &ciphertext).unwrap();
    assert_eq!(decoded.invite.owner, owner.public_key().to_hex());
    assert_eq!(decoded.invite.inviter, device.public_key().to_hex());
    assert!(decoded.token.is_none());
    assert!(!String::from_utf8_lossy(&ciphertext).contains("sharedSecret"));
    let id = "upload".to_string();
    core.pending_invite_upload = Some((id.clone(), key.clone()));
    core.finish_invite_upload(
        id.clone(),
        Keys::generate().public_key().to_hex(),
        device.public_key().to_hex(),
        Ok(issued.url.clone()),
    );
    assert!(!core.issued_invites[&key].published);
    core.finish_invite_upload(
        id,
        owner.public_key().to_hex(),
        device.public_key().to_hex(),
        Ok(issued.url.clone()),
    );
    let snapshot = core.build_public_invite_snapshot().unwrap();
    assert_eq!(snapshot.url, issued.url);
    assert!(snapshot.title.starts_with("Chat with "));
    assert!(crate::core::invites::parse_public_invite_input(&snapshot.legacy_url).is_ok());
    let restored = crate::core::issued_invites::load_issued_invites(
        &core.private_chat_invite_storage().unwrap(),
    )
    .unwrap();
    assert!(restored[&key].published);
}

#[test]
fn native_private_invite_failed_upload_does_not_expose_a_link() {
    let owner = Keys::generate();
    let device = Keys::generate();
    let mut core = logged_in_test_core("native-invite-failed-upload", &owner, &device);
    let (key, _) = core.prepare_issued_invite(None, None, None).unwrap();
    core.pending_invite_upload = Some(("upload".into(), key));
    core.finish_invite_upload(
        "upload".into(),
        owner.public_key().to_hex(),
        device.public_key().to_hex(),
        Err("Offline".into()),
    );
    assert!(core.build_public_invite_snapshot().is_none());
    assert!(!core.state.busy.creating_invite);
    assert_eq!(core.state.toast.as_deref(), Some("Offline"));
}

#[test]
fn native_group_invite_limits_revocation_expiry_and_removed_member_reuse() {
    let owner = Keys::generate();
    let device = Keys::generate();
    let mut core = logged_in_test_core("native-group-invite", &owner, &device);
    core.create_group("Picnic", &[]);
    let group_id = core.groups.keys().next().unwrap().clone();
    let (key, issued) =
        publish_issued_invite_for_test(&mut core, Some(&group_id), Some(1), Some(30 * 86400));
    let alice = Keys::generate().public_key();
    let bob = Keys::generate().public_key();
    assert!(issued.record.legacy_url().unwrap().contains("sharedSecret"));
    assert_eq!(core.admit_invite_request(&issued, alice).unwrap(), "added");
    assert_eq!(
        core.admit_invite_request(&issued, alice).unwrap(),
        "already-member"
    );
    assert_eq!(core.admit_invite_request(&issued, bob).unwrap(), "full");
    assert_eq!(core.group_invite_snapshots(&group_id)[0].use_count, 1);
    assert!(
        !core.threads.contains_key(&alice.to_hex()),
        "A group join must not create an empty DM"
    );
    // Restore the protocol engine to prove both the member and use ledger survived.
    let storage = Arc::new(core.private_chat_invite_storage().unwrap());
    let restored =
        ProtocolEngine::load_or_create_for_local_device(storage, owner.public_key(), &device)
            .unwrap();
    assert_eq!(
        restored.group_invite_use_count(&group_id, issued.record.token.as_ref().unwrap()),
        1
    );
    core.protocol_engine = Some(restored);
    core.remove_group_member(&group_id, &alice.to_hex());
    assert_eq!(core.admit_invite_request(&issued, alice).unwrap(), "used");
    let mut expired = issued.clone();
    expired.record.expires_at = Some(1);
    assert_eq!(core.admit_invite_request(&expired, bob).unwrap(), "expired");
    core.revoke_group_invite(&group_id, &key);
    let revoked = core.issued_invites[&key].clone();
    assert_eq!(
        core.admit_invite_request(&revoked, bob).unwrap(),
        "unavailable"
    );
    assert!(core.group_invite_snapshots(&group_id).is_empty());
}

#[test]
fn native_group_invite_requires_current_admin_and_authenticated_controls() {
    let owner = Keys::generate();
    let device = Keys::generate();
    let mut core = logged_in_test_core("native-invite-admin", &owner, &device);
    core.create_group("Picnic", &[]);
    let group_id = core.groups.keys().next().unwrap().clone();
    let (_, issued) = publish_issued_invite_for_test(&mut core, Some(&group_id), None, None);
    let peer = Keys::generate().public_key();
    let request =
        serde_json::json!({"v":1,"groupId":group_id,"token":issued.record.token}).to_string();
    assert!(core.receive_group_invite_request(peer, None, &request));
    assert_eq!(core.group_invite_snapshots(&group_id)[0].use_count, 0);
    for content in ["null", "[]", "{}", "{\"v\":1}"] {
        assert!(core.receive_group_invite_request(peer, Some(peer), content));
    }
    core.groups.get_mut(&group_id).unwrap().admins.clear();
    assert_eq!(
        core.admit_invite_request(&issued, peer).unwrap(),
        "unavailable"
    );
    assert!(core
        .prepare_issued_invite(Some(&group_id), None, None)
        .is_err());
}

#[test]
fn native_group_invite_retry_repairs_interrupted_membership_projection() {
    let owner = Keys::generate();
    let device = Keys::generate();
    let mut core = logged_in_test_core("native-invite-projection-retry", &owner, &device);
    core.create_group("Picnic", &[]);
    let group_id = core.groups.keys().next().unwrap().clone();
    let (_, issued) = publish_issued_invite_for_test(&mut core, Some(&group_id), Some(1), None);
    let peer = Keys::generate().public_key();
    let token = issued.record.token.as_ref().unwrap();
    core.protocol_engine
        .as_mut()
        .unwrap()
        .admit_group_invite_member(&group_id, token, peer, Some(1))
        .unwrap();
    // Crash after the atomic engine commit, before updating app-state groups.
    assert!(!core.groups[&group_id]
        .members
        .contains(&NdrOwnerPubkey::from_bytes(peer.to_bytes())));
    let storage = Arc::new(core.private_chat_invite_storage().unwrap());
    core.protocol_engine = Some(
        ProtocolEngine::load_or_create_for_local_device(storage, owner.public_key(), &device)
            .unwrap(),
    );
    assert_eq!(
        core.admit_invite_request(&issued, peer).unwrap(),
        "already-member"
    );
    assert_eq!(core.group_invite_snapshots(&group_id)[0].use_count, 1);
    assert!(core.groups[&group_id]
        .members
        .contains(&NdrOwnerPubkey::from_bytes(peer.to_bytes())));
    let chat_id = group_chat_id(&group_id);
    assert!(
        core.threads[&chat_id].messages.iter().any(|message| {
            message.kind == ChatMessageKind::System
                && message.body.ends_with(" joined via invite link")
                && message.system_notice_owner_pubkey_hex.as_deref() == Some(peer.to_hex().as_str())
        }),
        "Recovered invite admission must show joined via invite link"
    );
}

#[test]
fn native_group_invite_storage_failure_rolls_back_membership_and_use_together() {
    let owner = Keys::generate();
    let device = Keys::generate();
    let mut core = logged_in_test_core("native-invite-atomic", &owner, &device);
    core.create_group("Picnic", &[]);
    let group_id = core.groups.keys().next().unwrap().clone();
    let (_, issued) = publish_issued_invite_for_test(&mut core, Some(&group_id), Some(1), None);
    let peer = Keys::generate().public_key();
    let connection = core.app_store.shared();
    connection.lock().unwrap().execute_batch(
        "CREATE TEMP TRIGGER fail_invite_insert BEFORE INSERT ON ndr_kv BEGIN SELECT RAISE(ABORT, 'injected admission failure'); END;
         CREATE TEMP TRIGGER fail_invite_update BEFORE UPDATE ON ndr_kv BEGIN SELECT RAISE(ABORT, 'injected admission failure'); END;"
    ).unwrap();
    assert!(core.admit_invite_request(&issued, peer).is_err());
    assert_eq!(core.group_invite_snapshots(&group_id)[0].use_count, 0);
    assert!(!core.groups[&group_id]
        .members
        .contains(&NdrOwnerPubkey::from_bytes(peer.to_bytes())));
    connection
        .lock()
        .unwrap()
        .execute_batch("DROP TRIGGER fail_invite_insert; DROP TRIGGER fail_invite_update;")
        .unwrap();
    assert_eq!(core.admit_invite_request(&issued, peer).unwrap(), "added");
    assert_eq!(core.group_invite_snapshots(&group_id)[0].use_count, 1);
}

impl AppCore {
    pub(super) fn create_legacy_invite_for_test(&mut self) {
        if !self.can_use_chats() {
            self.state.toast = Some(chat_unavailable_message(self.logged_in.as_ref()).to_string());
            self.emit_state();
            return;
        }

        self.state.busy.creating_invite = true;
        self.emit_state();

        let result = (|| -> anyhow::Result<Invite> {
            let logged_in = self
                .logged_in
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("Create or restore a profile first."))?;
            let device_pubkey = logged_in.device_keys.public_key();
            let device_id = device_pubkey.to_hex();
            let mut invite = Invite::create_new(device_pubkey, Some(device_id), Some(1))?;
            invite.owner_public_key = Some(logged_in.owner_pubkey);
            invite.purpose = Some("private".to_string());
            Ok(invite)
        })();

        match result {
            Ok(invite) => {
                self.ensure_local_app_keys_for_public_invite();
                if let Err(error) = self.store_private_chat_invite(&invite) {
                    self.state.toast = Some(error.to_string());
                } else {
                    self.private_chat_invites.insert(
                        crate::core::invites::private_chat_invite_key(&invite),
                        invite,
                    );
                    self.mark_mobile_push_dirty();
                    self.request_protocol_subscription_refresh();
                    self.persist_best_effort();
                }
            }
            Err(error) => {
                self.state.toast = Some(error.to_string());
            }
        }

        self.state.busy.creating_invite = false;
        self.rebuild_state();
        self.emit_state();
    }
}

#[test]
fn native_personal_invite_rewrapped_response_cannot_reset_a_session() {
    let owner = Keys::generate();
    let device = Keys::generate();
    let peer_owner = Keys::generate();
    let peer_device = Keys::generate();
    let mut core = logged_in_test_core("native-reusable-replay", &owner, &device);
    publish_personal_invite_for_test(&mut core);
    let invite = crate::core::invites::parse_public_invite_input(
        &core.state.public_invite.as_ref().unwrap().legacy_url,
    )
    .unwrap();
    let (_, mut envelope) = invite
        .accept_with_owner(
            peer_device.public_key(),
            peer_device.secret_key().to_secret_bytes(),
            Some(peer_device.public_key().to_hex()),
            Some(peer_owner.public_key()),
        )
        .unwrap();
    core.handle_relay_event(invite_response_event(&envelope).unwrap());
    prove_invite_owner(&mut core, &peer_owner, &peer_device, 10);
    assert_eq!(
        core.protocol_engine
            .as_ref()
            .unwrap()
            .active_session_count_for_owner(peer_owner.public_key()),
        1
    );
    core.send_message(
        &peer_owner.public_key().to_hex(),
        "advance the ratchet",
        None,
    );
    let before = serde_json::to_value(
        core.protocol_engine
            .as_ref()
            .unwrap()
            .session_manager_snapshot_for_test(),
    )
    .unwrap();
    envelope.created_at = NdrUnixSeconds(envelope.created_at.get() + 1);
    core.handle_relay_event(invite_response_event(&envelope).unwrap());
    let after = serde_json::to_value(
        core.protocol_engine
            .as_ref()
            .unwrap()
            .session_manager_snapshot_for_test(),
    )
    .unwrap();
    assert_eq!(
        after, before,
        "A new outer wrapper must not reinstall the old session"
    );
    assert!(core
        .build_public_invite_snapshot()
        .unwrap()
        .url
        .contains("/#/nhash1"));
}

#[test]
fn group_invite_join_notice_propagates_privately_to_members_siblings_and_joiner() {
    // Owner 0 = Admin (devices 0 & 1), Owner 1 = Bob (device 2), Owner 2 = Carol (devices 3 & 4).
    let mut farm = GroupScaleFarm::new(&[2, 1, 2]);
    let admin_owner = farm.owners[0].public_key();
    let bob_owner = farm.owners[1].public_key();
    let carol_owner = farm.owners[2].public_key();
    for device in &mut farm.devices {
        for (pk, name) in [
            (admin_owner, "Admin"),
            (bob_owner, "Bob"),
            (carol_owner, "Carol"),
        ] {
            device.core.owner_profiles.insert(
                pk.to_hex(),
                OwnerProfileRecord {
                    display_name: Some(name.to_string()),
                    ..Default::default()
                },
            );
        }
    }
    farm.pump();
    farm.devices[0].core.create_group("Picnic", &[]);
    let group_id = farm.devices[0].core.groups.keys().next().unwrap().clone();
    let chat_id = group_chat_id(&group_id);
    farm.pump();
    farm.retry();

    // Direct add of Bob must stay "Bob was added to the group".
    farm.add_members(&group_id, 1..2);
    farm.retry();
    for admin_slot in [0, 1] {
        assert!(
            farm.devices[admin_slot].core.threads[&chat_id]
                .messages
                .iter()
                .any(|m| {
                    m.kind == ChatMessageKind::System
                        && m.body == "Bob was added to the group"
                        && m.system_notice_owner_pubkey_hex.as_deref()
                            == Some(bob_owner.to_hex().as_str())
                }),
            "direct add on admin device {admin_slot} must keep 'was added to the group'"
        );
    }

    // Bob's chat is not open so unread tracking is exercised across the refinement.
    farm.devices[2].core.active_chat_id = None;
    let bob_unread_before = farm.devices[2].core.threads[&chat_id].unread_count;

    // Issue a group invite on admin device 0 and have Carol join through the real invite flow.
    let (_, issued) =
        publish_issued_invite_for_test(&mut farm.devices[0].core, Some(&group_id), Some(10), None);
    let invite_token = issued.record.token.clone().unwrap();
    let pending_before: HashSet<String> = farm.devices[0]
        .core
        .pending_relay_publishes
        .keys()
        .cloned()
        .collect();
    let raw_before = farm.history.len();

    // Carol records her pending invite and joins via the real invite handshake + kind 10461.
    let invite_url = issued.record.legacy_url().unwrap();
    farm.devices[3]
        .core
        .accept_invite_input(&invite_url, Some(issued.record.clone()), None);
    assert!(matches!(
        farm.devices[3].core.state.toast.as_deref(),
        Some("Verifying the invite owner's device…" | "Waiting for the group admin to connect…")
    ));

    // Pump Carol's verification + invite handshake + join request to Admin, then
    // pump Admin's admission + encrypted kind 10463 control to Bob, sibling, and Carol.
    farm.pump();
    farm.retry();
    farm.pump();
    farm.retry();

    // Wire-level privacy inspection over all events published during Carol's join.
    let admin_sender_keys = farm.devices[0]
        .core
        .protocol_engine
        .as_ref()
        .unwrap()
        .known_group_sender_event_pubkeys();
    let admin_device_hex = farm.devices[0].keys.public_key().to_hex();
    let admin_owner_hex = admin_owner.to_hex();
    let carol_owner_hex = carol_owner.to_hex();
    let new_events = &farm.history[raw_before..];
    assert!(
        new_events
            .iter()
            .any(|event| admin_sender_keys.contains(&event.pubkey)
                && event.kind.as_u16() as u32 == MESSAGE_EVENT_KIND),
        "admin admission must publish the encrypted kind 10463 control under its anonymous per-group sender key"
    );
    for event in new_events {
        assert_ne!(
            event.kind.as_u16(),
            groups::GROUP_INVITE_JOIN_NOTICE_KIND as u16,
            "control kind 10463 must never appear unencrypted on the outer wire"
        );
        assert_ne!(event.kind.as_u16(), 10461);
        assert_ne!(event.kind.as_u16(), 10462);
        if event.kind.as_u16() as u32 == MESSAGE_EVENT_KIND {
            let serialized = serde_json::to_string(event).unwrap();
            assert!(
                event.tags.public_keys().next().is_none(),
                "kind 1060 events must never carry recipient p tags"
            );
            assert!(
                !serialized.contains(&invite_token),
                "outer event must never leak the invite token"
            );
            assert!(
                !serialized.contains(&group_id),
                "outer event must never leak the group ID"
            );
            if admin_sender_keys.contains(&event.pubkey) {
                assert_ne!(event.pubkey.to_hex(), admin_owner_hex);
                assert_ne!(event.pubkey.to_hex(), admin_device_hex);
                assert_ne!(event.pubkey.to_hex(), carol_owner_hex);
            }
        }
    }
    assert!(farm.devices[0]
        .core
        .pending_relay_publishes
        .keys()
        .filter(|id| !pending_before.contains(*id))
        .all(|id| {
            let event: Event =
                serde_json::from_str(&farm.devices[0].core.pending_relay_publishes[id].event_json)
                    .unwrap();
            event.kind.as_u16() != groups::GROUP_INVITE_JOIN_NOTICE_KIND as u16
        }));

    // Admin device 0, admin sibling device 1, and Bob (device 2) all show
    // "Carol joined via invite link" with a single profile-linked system notice.
    for slot in [0, 1, 2] {
        let notices: Vec<_> = farm.devices[slot].core.threads[&chat_id]
            .messages
            .iter()
            .filter(|m| {
                m.kind == ChatMessageKind::System
                    && m.system_notice_owner_pubkey_hex.as_deref() == Some(carol_owner_hex.as_str())
            })
            .collect();
        assert_eq!(
            notices.len(),
            1,
            "device {slot} must have exactly one join notice for Carol (no duplicates)"
        );
        assert_eq!(
            notices[0].body, "Carol joined via invite link",
            "device {slot} must show invite-link join wording"
        );
        farm.devices[slot].core.rebuild_state();
        assert_eq!(
            farm.devices[slot]
                .core
                .state
                .chat_list
                .iter()
                .find(|chat| chat.chat_id == chat_id)
                .unwrap()
                .last_message_preview
                .as_deref(),
            Some("Carol joined via invite link"),
            "device {slot} chat preview must reflect invite-link join wording"
        );
    }

    // Upgrading Bob's notice in place must not double-count unread messages.
    assert_eq!(
        farm.devices[2].core.threads[&chat_id].unread_count,
        bob_unread_before + 1
    );

    // Carol (both her joining device 3 and linked sibling device 4) sees
    // "You joined via invite link" instead of "Group created: Picnic".
    for carol_slot in [3, 4] {
        let carol_system: Vec<_> = farm.devices[carol_slot].core.threads[&chat_id]
            .messages
            .iter()
            .filter(|m| m.kind == ChatMessageKind::System)
            .map(|m| m.body.as_str())
            .collect();
        assert_eq!(
            carol_system,
            vec!["You joined via invite link"],
            "joiner device {carol_slot} must show 'You joined via invite link'"
        );
    }

    // Verify SQLite persistence keeps the upgraded notice body on Bob's device.
    farm.devices[2].core.persist_best_effort_inner();
    let conn = farm.devices[2].core.app_store.shared();
    let conn = conn.lock().unwrap();
    let restored = storage::load_recent_messages(&conn, &chat_id, 50).unwrap();
    assert!(
        restored.iter().any(|m| {
            m.body == "Carol joined via invite link"
                && m.system_notice_owner_pubkey_hex.as_deref() == Some(carol_owner_hex.as_str())
        }),
        "upgraded invite-link notice must be persisted to SQLite"
    );

    // Verify mobile push never raises a visible alert for kind 10463.
    let push_kind = groups::GROUP_INVITE_JOIN_NOTICE_KIND as u64;
    let resolution = decrypt_mobile_push_notification(
        farm.devices[2]._dir.path().to_string_lossy().into_owned(),
        bob_owner.to_hex(),
        farm.devices[2].keys.secret_key().to_secret_hex(),
        serde_json::json!({
            "event": new_events.iter().find(|e| admin_sender_keys.contains(&e.pubkey)).unwrap(),
            "title": "Iris Chat",
            "body": "New message",
        })
        .to_string(),
    );
    assert!(
        !resolution.should_show,
        "group invite join notice (kind {push_kind}) must never show a foreground mobile push"
    );
}

#[test]
fn group_invite_join_notice_rejects_non_admin_and_stale_revisions_and_clears_rejected_pending() {
    let admin = Keys::generate();
    let admin_device = Keys::generate();
    let bob = Keys::generate();
    let carol = Keys::generate();
    let dave = Keys::generate();
    let mut core = logged_in_test_core("invite-notice-guard", &bob, &Keys::generate());
    for (pk, name) in [
        (admin.public_key(), "Admin"),
        (bob.public_key(), "Bob"),
        (carol.public_key(), "Carol"),
        (dave.public_key(), "Dave"),
    ] {
        core.owner_profiles.insert(
            pk.to_hex(),
            OwnerProfileRecord {
                display_name: Some(name.to_string()),
                ..Default::default()
            },
        );
    }
    let group_id = "guarded-group";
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

    // Rev 2: Carol is added (manually or via invite).
    let mut rev2 = rev1.clone();
    rev2.revision = 2;
    rev2.members.push(ndr_owner_pubkey(carol.public_key()));
    core.apply_group_decrypted_event(GroupIncomingEvent::MetadataUpdated(rev2.clone()));

    // Non-admin (Dave/Bob) cannot rewrite Carol's notice.
    let forge = serde_json::json!({
        "v": 1,
        "member": carol.public_key().to_hex(),
        "revision": 2,
    })
    .to_string();
    core.apply_group_invite_join_notice(&chat_id, bob.public_key(), &forge);
    assert_eq!(
        core.threads[&chat_id].messages.last().unwrap().body,
        "Carol was added to the group"
    );

    // Rev 3: Carol leaves. Rev 4: Carol is manually re-added.
    let mut rev3 = rev2.clone();
    rev3.revision = 3;
    rev3.members
        .retain(|m| *m != ndr_owner_pubkey(carol.public_key()));
    core.apply_group_decrypted_event(GroupIncomingEvent::MetadataUpdated(rev3.clone()));
    let mut rev4 = rev3.clone();
    rev4.revision = 4;
    rev4.members.push(ndr_owner_pubkey(carol.public_key()));
    core.apply_group_decrypted_event(GroupIncomingEvent::MetadataUpdated(rev4));

    // A stale rev-2 invite-join control from Admin must NOT rewrite rev-4's manual re-add.
    core.apply_group_invite_join_notice(&chat_id, admin.public_key(), &forge);
    assert_eq!(
        core.threads[&chat_id].messages.last().unwrap().body,
        "Carol was added to the group"
    );

    // After a restart (empty in-memory map), a valid rev-4 admin control still upgrades rev-4.
    core.group_member_add_notice_ids.clear();
    let rev4_notice = serde_json::json!({
        "v": 1,
        "member": carol.public_key().to_hex(),
        "revision": 4,
    })
    .to_string();
    core.apply_group_invite_join_notice(&chat_id, admin.public_key(), &rev4_notice);
    assert_eq!(
        core.threads[&chat_id].messages.last().unwrap().body,
        "Carol joined via invite link"
    );
    // Earlier rev-2 manual add before Carol left must remain untouched.
    assert!(
        core.threads[&chat_id]
            .messages
            .iter()
            .any(|m| m.body == "Carol was added to the group"),
        "historical manual add before removal must not be rewritten"
    );

    // Rejected group invite clears pending-group-invite-v1 so a later manual add
    // does not show "You joined via invite link".
    let mut joiner = logged_in_test_core("invite-rejected-pending", &dave, &Keys::generate());
    let mut admin_core = logged_in_test_core("invite-rejected-admin", &admin, &admin_device);
    admin_core.create_group("Picnic", &[]);
    let picnic_id = admin_core.groups.keys().next().unwrap().clone();
    let (_, issued) =
        publish_issued_invite_for_test(&mut admin_core, Some(&picnic_id), Some(1), None);
    joiner
        .private_chat_invite_storage()
        .unwrap()
        .put(
            &format!("pending-group-invite-v1/{picnic_id}"),
            serde_json::to_string(&issued.record).unwrap(),
        )
        .unwrap();
    let rejected = serde_json::json!({
        "v": 1,
        "groupId": picnic_id,
        "token": issued.record.token,
        "status": "expired",
    })
    .to_string();
    assert!(joiner.receive_group_invite_result(
        admin.public_key(),
        Some(admin_device.public_key()),
        &rejected
    ));
    let manual_add = test_group_snapshot(
        &picnic_id,
        "Picnic",
        admin.public_key(),
        vec![admin.public_key(), dave.public_key()],
        vec![admin.public_key()],
        2,
    );
    joiner.apply_group_decrypted_event(GroupIncomingEvent::MetadataUpdated(manual_add));
    assert_eq!(
        joiner.threads[&group_chat_id(&picnic_id)].messages[0].body,
        "Group created: Picnic"
    );
}
