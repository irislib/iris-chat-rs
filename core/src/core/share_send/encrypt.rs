use super::*;
use crate::core::publishing::message_event_names_nobody;
use nostr::JsonUtil;
use std::collections::HashMap;

pub(super) struct SharePrivacyContext<'a> {
    pub(super) owner_pubkey: PublicKey,
    pub(super) device_pubkey: PublicKey,
    pub(super) local_invite_pubkey_hex: Option<String>,
    pub(super) app_keys: &'a [KnownAppKeys],
}

impl SharePrivacyContext<'_> {
    fn is_public_identity_signer(&self, signer: PublicKey) -> bool {
        if signer == self.owner_pubkey || signer == self.device_pubkey {
            return true;
        }
        let hex = signer.to_hex();
        if self.local_invite_pubkey_hex.as_deref() == Some(hex.as_str()) {
            return true;
        }
        self.app_keys.iter().any(|keys| {
            keys.owner_pubkey_hex == hex
                || keys
                    .devices
                    .iter()
                    .any(|device| device.identity_pubkey_hex == hex)
        })
    }

    pub(super) fn protocol_publication_allowed(
        &self,
        publish: &ProtocolPublish,
        engine: &ProtocolEngine,
    ) -> bool {
        if !publish.is_publishable() || !self.private_event_allowed(&publish.event) {
            return false;
        }
        publish.carrier != ProtocolCarrier::SharedGroup
            || (publish.event.kind.as_u16() as u32 == MESSAGE_EVENT_KIND
                && engine.owns_group_data_stream(&publish.chat_id, publish.event.pubkey))
    }

    fn private_event_allowed(&self, event: &Event) -> bool {
        let kind = event.kind.as_u16() as u32;
        if nostr_double_ratchet::is_group_roster_fact_event(event)
            || (kind == MESSAGE_EVENT_KIND && !message_event_names_nobody(event))
            || (kind == INVITE_RESPONSE_KIND && event.tags.public_keys().count() != 1)
        {
            return false;
        }
        let private_envelope = matches!(kind, MESSAGE_EVENT_KIND | INVITE_RESPONSE_KIND);
        if private_envelope && !nostr_double_ratchet::has_metadata_privacy_version(event) {
            return false;
        }
        !private_envelope || !self.is_public_identity_signer(event.pubkey)
    }
}

pub(super) struct EncryptedTargetOutcome {
    pub(super) message_id: String,
    pub(super) publishes: Vec<PendingRelayPublish>,
    pub(super) queued_without_session: bool,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn encrypt_and_store_direct_message(
    chat_id: &str,
    wire_text: &str,
    now_secs: u64,
    expires_at_secs: Option<u64>,
    author_name: &str,
    author_picture_url: &Option<String>,
    owner_pubkey: PublicKey,
    owner_hex: &str,
    threads: &mut BTreeMap<String, ThreadRecord>,
    app_store: &mut AppStore,
    protocol_engine: &mut ProtocolEngine,
    attachment_store: &Option<Arc<AttachmentChunkStore>>,
    staged_roots: &[Hash],
    privacy: &SharePrivacyContext<'_>,
    active_chat_id: Option<&str>,
) -> anyhow::Result<EncryptedTargetOutcome> {
    let (normalized_chat_id, peer_pubkey) = parse_peer_input(chat_id)?;
    let mut options = pairwise_codec::EncodeOptions::new(now_secs, unix_now_ms());
    if let Some(expires_at_secs) = expires_at_secs {
        options = options.with_expiration(expires_at_secs);
    }
    let rumor = loop {
        let candidate =
            pairwise_codec::message_event(owner_pubkey, wire_text.to_string(), options)?;
        let id = candidate.id.map(|id| id.to_hex()).unwrap_or_default();
        if !app_store.message_exists_or_deleted(&normalized_chat_id, Some(&id), None)? {
            break candidate;
        }
        options.millis = options.millis.saturating_add(1);
    };
    let initial_id = rumor.id.map(|id| id.to_hex()).unwrap_or_default();

    if let Some(store) = attachment_store {
        if !staged_roots.is_empty() {
            let _ = store.bind_message(staged_roots, &normalized_chat_id, &initial_id)?;
        }
    }

    let mut message = build_outgoing_snapshot(
        initial_id.clone(),
        &normalized_chat_id,
        wire_text,
        now_secs,
        expires_at_secs,
        author_name,
        author_picture_url,
        owner_hex,
        DeliveryState::Queued,
    );
    let thread = ensure_share_thread(threads, &normalized_chat_id, now_secs);
    thread.messages.push(message.clone());
    app_store.save_outgoing_event(thread, &message, &rumor)?;

    if let Some(store) = attachment_store {
        for root in staged_roots {
            let _ = store.resolve_staged(root, true);
        }
    }

    let readiness = protocol_engine.direct_send_readiness(peer_pubkey);
    if !readiness.is_ready() {
        let _ = app_store.save_share_thread_message(thread, &message, active_chat_id, &[])?;
        return Ok(EncryptedTargetOutcome {
            message_id: message.id,
            publishes: Vec::new(),
            queued_without_session: true,
        });
    }

    let sent = protocol_engine.send_direct_unsigned_event(
        peer_pubkey,
        &normalized_chat_id,
        rumor,
        unix_now(),
    )?;

    if sent.event_ids.is_empty() && peer_pubkey == owner_pubkey {
        message.id = sent.message_id;
        message.delivery = DeliveryState::Sent;
        replace_last_thread_message(thread, &message);
        let _ = app_store.save_share_thread_message(thread, &message, active_chat_id, &[])?;
        return Ok(EncryptedTargetOutcome {
            message_id: message.id,
            publishes: Vec::new(),
            queued_without_session: false,
        });
    }

    if sent.event_ids.is_empty() {
        let _ = app_store.save_share_thread_message(thread, &message, active_chat_id, &[])?;
        return Ok(EncryptedTargetOutcome {
            message_id: message.id,
            publishes: Vec::new(),
            queued_without_session: true,
        });
    }

    message.id = sent.message_id;
    let mut publishes = Vec::new();
    let mut seen_event_ids = Vec::new();
    for effect in sent.effects {
        let ProtocolEffect::Publish(publish) = effect;
        if !privacy.protocol_publication_allowed(&publish, protocol_engine) {
            continue;
        }
        let pending = pending_from_protocol_publish(owner_hex, &publish);
        app_store
            .upsert_pending_relay_publish_with_authored_at(&pending, publish.authored_at_secs)?;
        seen_event_ids.push(pending.event_id.clone());
        if pending.inner_event_id.as_deref() == Some(message.id.as_str()) {
            push_unique_string(
                &mut message.delivery_trace.outer_event_ids,
                &pending.event_id,
            );
            push_unique_string(
                &mut message.delivery_trace.pending_relay_event_ids,
                &pending.event_id,
            );
        }
        publishes.push(pending);
    }
    message.delivery = if publishes.is_empty() {
        DeliveryState::Sent
    } else {
        DeliveryState::Pending
    };
    replace_last_thread_message(thread, &message);
    let _ =
        app_store.save_share_thread_message(thread, &message, active_chat_id, &seen_event_ids)?;
    Ok(EncryptedTargetOutcome {
        message_id: message.id,
        publishes,
        queued_without_session: false,
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn encrypt_and_store_group_message(
    chat_id: &str,
    wire_text: &str,
    now_secs: u64,
    expires_at_secs: Option<u64>,
    author_name: &str,
    author_picture_url: &Option<String>,
    owner_pubkey: PublicKey,
    owner_hex: &str,
    groups: &BTreeMap<String, GroupSnapshot>,
    threads: &mut BTreeMap<String, ThreadRecord>,
    app_store: &mut AppStore,
    protocol_engine: &mut ProtocolEngine,
    attachment_store: &Option<Arc<AttachmentChunkStore>>,
    staged_roots: &[Hash],
    privacy: &SharePrivacyContext<'_>,
    active_chat_id: Option<&str>,
) -> anyhow::Result<EncryptedTargetOutcome> {
    let group_id =
        parse_group_id_from_chat_id(chat_id).ok_or_else(|| anyhow::anyhow!("Invalid group id."))?;
    let _group = groups
        .get(&group_id)
        .ok_or_else(|| anyhow::anyhow!("Group could not be found."))?;

    let millis = unix_now_ms();
    let mut tags = vec![
        nostr::Tag::parse(["l", &group_id])?,
        nostr::Tag::parse(["ms", &millis.to_string()])?,
        nostr::Tag::parse([
            "iris-message-id",
            &uuid::Uuid::new_v4().simple().to_string(),
        ])?,
    ];
    if let Some(expiration) = expires_at_secs {
        tags.push(nostr::Tag::parse(["expiration", &expiration.to_string()])?);
    }
    let mut rumor = UnsignedEvent::new(
        owner_pubkey,
        Timestamp::from_secs(now_secs),
        Kind::Custom(CHAT_MESSAGE_KIND as u16),
        tags,
        wire_text.to_string(),
    );
    rumor.ensure_id();
    let message_id = rumor.id().to_hex();
    let payload = serde_json::to_vec(&rumor)?;

    if let Some(store) = attachment_store {
        if !staged_roots.is_empty() {
            let _ = store.bind_message(staged_roots, chat_id, &message_id)?;
        }
    }

    let mut message = build_outgoing_snapshot(
        message_id.clone(),
        chat_id,
        wire_text,
        now_secs,
        expires_at_secs,
        author_name,
        author_picture_url,
        owner_hex,
        DeliveryState::Queued,
    );
    let thread = ensure_share_thread(threads, chat_id, now_secs);
    thread.messages.push(message.clone());
    let _ = app_store.save_share_thread_message(thread, &message, active_chat_id, &[])?;

    if let Some(store) = attachment_store {
        for root in staged_roots {
            let _ = store.resolve_staged(root, true);
        }
    }

    let sent = protocol_engine.send_group_payload(&group_id, payload, Some(message_id.clone()))?;
    let batch: Vec<(PendingRelayPublish, Option<u64>)> = sent
        .effects
        .iter()
        .filter_map(|effect| {
            let ProtocolEffect::Publish(publish) = effect;
            if !privacy.protocol_publication_allowed(publish, protocol_engine) {
                return None;
            }
            Some((
                pending_from_protocol_publish(owner_hex, publish),
                publish.authored_at_secs,
            ))
        })
        .collect();

    let committed = if batch.is_empty() {
        Vec::new()
    } else {
        let existing = app_store.insert_pending_relay_publish_batch(&batch)?;
        let _ = protocol_engine.ack_group_publish_effects(&sent.effects);
        let mut by_id: HashMap<String, PendingRelayPublish> = existing
            .into_iter()
            .map(|row| (row.event_id.clone(), row))
            .collect();
        batch
            .into_iter()
            .map(|(row, _)| by_id.remove(&row.event_id).unwrap_or(row))
            .collect()
    };

    let mut seen_event_ids = Vec::with_capacity(committed.len());
    for pending in &committed {
        seen_event_ids.push(pending.event_id.clone());
        if pending.inner_event_id.as_deref() == Some(message.id.as_str()) {
            push_unique_string(
                &mut message.delivery_trace.outer_event_ids,
                &pending.event_id,
            );
            push_unique_string(
                &mut message.delivery_trace.pending_relay_event_ids,
                &pending.event_id,
            );
        }
    }

    let queued_without_session = committed.is_empty() && sent.has_pending_deliveries;
    message.delivery = if committed.is_empty() {
        if sent.has_pending_deliveries {
            DeliveryState::Queued
        } else {
            DeliveryState::Sent
        }
    } else {
        DeliveryState::Pending
    };
    replace_last_thread_message(thread, &message);
    let _ =
        app_store.save_share_thread_message(thread, &message, active_chat_id, &seen_event_ids)?;

    Ok(EncryptedTargetOutcome {
        message_id: message.id,
        publishes: committed,
        queued_without_session,
    })
}

fn pending_from_protocol_publish(
    owner_hex: &str,
    publish: &ProtocolPublish,
) -> PendingRelayPublish {
    PendingRelayPublish {
        owner_pubkey_hex: owner_hex.to_string(),
        event_id: publish.event.id.to_hex(),
        label: if publish.carrier == ProtocolCarrier::SharedGroup {
            GROUP_DATA_PUBLISH_LABEL
        } else {
            APPCORE_PROTOCOL_LABEL
        }
        .to_string(),
        event_json: publish.event.as_json(),
        inner_event_id: publish.inner_event_id.clone(),
        chat_id: Some(publish.chat_id.clone()),
        created_at_secs: publish.event.created_at.as_secs(),
        attempt_count: 0,
        last_error: None,
        pairwise_device_hex: publish
            .carrier
            .pairwise_device()
            .map(|device| device.to_hex()),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_outgoing_snapshot(
    message_id: String,
    chat_id: &str,
    wire_text: &str,
    created_at_secs: u64,
    expires_at_secs: Option<u64>,
    author_name: &str,
    author_picture_url: &Option<String>,
    owner_hex: &str,
    delivery: DeliveryState,
) -> ChatMessageSnapshot {
    let (body, attachments) = extract_message_attachments(wire_text);
    ChatMessageSnapshot {
        edit_history: Vec::new(),
        deleted_for_everyone: false,
        system_notice_owner_pubkey_hex: None,
        direct_transfer: None,
        call: None,
        id: message_id,
        chat_id: chat_id.to_string(),
        kind: ChatMessageKind::User,
        author: author_name.to_string(),
        author_owner_pubkey_hex: Some(owner_hex.to_string()),
        author_picture_url: author_picture_url.clone(),
        body,
        attachments,
        reactions: Vec::new(),
        reactors: Vec::new(),
        is_outgoing: true,
        created_at_secs,
        expires_at_secs,
        delivery,
        recipient_deliveries: Vec::new(),
        delivery_trace: MessageDeliveryTraceSnapshot::default(),
        source_event_id: None,
    }
}

fn ensure_share_thread<'a>(
    threads: &'a mut BTreeMap<String, ThreadRecord>,
    chat_id: &str,
    updated_at_secs: u64,
) -> &'a mut ThreadRecord {
    let thread = threads
        .entry(chat_id.to_string())
        .or_insert_with(|| ThreadRecord {
            chat_id: chat_id.to_string(),
            unread_count: 0,
            updated_at_secs,
            messages: Vec::new(),
            draft: String::new(),
        });
    thread.updated_at_secs = thread.updated_at_secs.max(updated_at_secs);
    thread
}

fn replace_last_thread_message(thread: &mut ThreadRecord, message: &ChatMessageSnapshot) {
    if let Some(last) = thread.messages.last_mut() {
        *last = message.clone();
    } else {
        thread.messages.push(message.clone());
    }
}

pub(super) fn push_unique_string(target: &mut Vec<String>, value: &str) {
    if !target.iter().any(|existing| existing == value) {
        target.push(value.to_string());
    }
}
