use super::*;

impl AppCore {
    pub(super) fn toggle_reaction(&mut self, chat_id: &str, message_id: &str, emoji: &str) {
        let emoji = emoji.trim();
        if chat_id.is_empty() || message_id.is_empty() || emoji.is_empty() {
            return;
        }
        let Some(normalized_chat_id) = self.normalize_chat_id(chat_id) else {
            return;
        };
        if !is_group_chat_id(&normalized_chat_id) && self.is_owner_blocked(&normalized_chat_id) {
            self.state.toast = Some("User is blocked.".to_string());
            self.emit_state();
            return;
        }
        if self.reject_removed_group_send(&normalized_chat_id) {
            return;
        }
        let Some(local_owner) = self
            .logged_in
            .as_ref()
            .map(|logged_in| logged_in.owner_pubkey.to_hex())
        else {
            return;
        };
        let Some(mut message) = self.message_for_mutation(&normalized_chat_id, message_id) else {
            return;
        };
        if message.deleted_for_everyone
            || message
                .expires_at_secs
                .is_some_and(|until| until <= unix_now().get())
        {
            return;
        }
        let outgoing_emoji = toggle_local_reaction(&mut message, &local_owner, emoji);
        if let Some(loaded) = self
            .threads
            .get_mut(&normalized_chat_id)
            .and_then(|thread| thread.messages.iter_mut().find(|m| m.id == message_id))
        {
            loaded.reactions = message.reactions.clone();
            loaded.reactors = message.reactors.clone();
        }
        if let Err(error) = self.app_store.save_message_reactions(
            &normalized_chat_id,
            message_id,
            &message.reactions,
            &message.reactors,
        ) {
            self.push_debug_log("storage.messages.reaction.error", error.to_string());
        }
        self.sync_request_acceptance(&normalized_chat_id);
        self.send_reaction(&normalized_chat_id, message_id, &outgoing_emoji);
        self.persist_best_effort();
        self.rebuild_state();
        self.emit_state();
    }

    pub(super) fn send_reaction(&mut self, chat_id: &str, message_id: &str, emoji: &str) {
        let Some(owner_pubkey) = self
            .logged_in
            .as_ref()
            .map(|logged_in| logged_in.owner_pubkey)
        else {
            return;
        };
        if parse_group_id_from_chat_id(chat_id).is_some() {
            self.send_group_event(
                chat_id,
                REACTION_KIND,
                emoji,
                vec![vec!["e".to_string(), message_id.to_string()]],
                None,
            );
            return;
        }

        if let Ok((_, peer)) = parse_peer_input(chat_id) {
            let Ok(target_tag) = nostr::Tag::parse(["e", message_id]) else {
                return;
            };
            let millis = self.next_device_sync_control_millis(
                chat_id,
                REACTION_KIND,
                &[target_tag],
                unix_now_ms(),
            );
            if let Ok(unsigned) = pairwise_codec::reaction_event(
                owner_pubkey,
                message_id.to_string(),
                emoji.to_string(),
                pairwise_codec::EncodeOptions::new(millis / 1000, millis),
            ) {
                self.send_protocol_engine_unsigned_event(peer, chat_id, unsigned, "reaction");
            } else if emoji.is_empty() {
                if let Ok(e_tag) = nostr::Tag::parse(["e", message_id]) {
                    let Ok(ms_tag) = nostr::Tag::parse(["ms", &millis.to_string()]) else {
                        return;
                    };
                    let unsigned = UnsignedEvent::new(
                        owner_pubkey,
                        Timestamp::from_secs(millis / 1000),
                        Kind::Custom(REACTION_KIND as u16),
                        vec![e_tag, ms_tag],
                        String::new(),
                    );
                    self.send_protocol_engine_unsigned_event(peer, chat_id, unsigned, "reaction");
                }
            }
        }
    }

    pub(super) fn apply_incoming_reaction_to_chat(
        &mut self,
        chat_id: &str,
        message_id: &str,
        sender_hex: &str,
        emoji: &str,
    ) {
        let local_owner = self
            .logged_in
            .as_ref()
            .map(|logged_in| logged_in.owner_pubkey.to_hex());
        let Some(mut message) = self.message_for_mutation(chat_id, message_id) else {
            return;
        };
        if message.deleted_for_everyone
            || message
                .expires_at_secs
                .is_some_and(|until| until <= unix_now().get())
        {
            return;
        }
        apply_reaction_from(&mut message, sender_hex, emoji, local_owner.as_deref());
        if let Some(loaded) = self
            .threads
            .get_mut(chat_id)
            .and_then(|thread| thread.messages.iter_mut().find(|m| m.id == message_id))
        {
            loaded.reactions = message.reactions.clone();
            loaded.reactors = message.reactors.clone();
        }
        if let Err(error) = self.app_store.save_message_reactions(
            chat_id,
            message_id,
            &message.reactions,
            &message.reactors,
        ) {
            self.push_debug_log("storage.messages.reaction.error", error.to_string());
        }
    }
}

/// Set the local user's reaction to `emoji`, replacing any prior reaction
/// they had on this message. Picking the same emoji again toggles it off.
///
/// Returns the emoji that should be broadcast: the new emoji on react,
/// or empty string for an unreact (so peers can clear the prior choice).
fn toggle_local_reaction(
    message: &mut ChatMessageSnapshot,
    local_owner: &str,
    emoji: &str,
) -> String {
    let emoji = emoji.trim();
    if emoji.is_empty() {
        // Treat as explicit unreact.
        apply_reaction_from(message, local_owner, "", Some(local_owner));
        return String::new();
    }

    let already_picked = message
        .reactors
        .iter()
        .any(|reactor| reactor.author == local_owner && reactor.emoji == emoji);

    if already_picked {
        apply_reaction_from(message, local_owner, "", Some(local_owner));
        String::new()
    } else {
        apply_reaction_from(message, local_owner, emoji, Some(local_owner));
        emoji.to_string()
    }
}

/// Record that `sender` now has `emoji` (or no reaction, when empty) on this
/// message. One reaction per sender — a new emoji replaces the old one.
fn apply_reaction_from(
    message: &mut ChatMessageSnapshot,
    sender: &str,
    emoji: &str,
    local_owner: Option<&str>,
) {
    if sender.is_empty() {
        return;
    }
    let emoji = emoji.trim().to_string();

    if let Some(index) = message
        .reactors
        .iter()
        .position(|reactor| reactor.author == sender)
    {
        if emoji.is_empty() {
            message.reactors.remove(index);
        } else if let Some(reactor) = message.reactors.get_mut(index) {
            reactor.emoji = emoji;
        }
    } else if !emoji.is_empty() {
        message.reactors.push(MessageReactor {
            author: sender.to_string(),
            display_name: String::new(),
            picture_url: None,
            emoji,
        });
    }

    rebuild_reaction_aggregate(message, local_owner);
}

/// Recompute `reactions` from `reactors`, sorted with the local user's
/// reaction first, then by descending count, then alphabetically.
fn rebuild_reaction_aggregate(message: &mut ChatMessageSnapshot, local_owner: Option<&str>) {
    use std::collections::BTreeMap;
    let mut counts: BTreeMap<String, (u64, bool)> = BTreeMap::new();
    for reactor in &message.reactors {
        if reactor.emoji.is_empty() {
            continue;
        }
        let entry = counts.entry(reactor.emoji.clone()).or_insert((0, false));
        entry.0 = entry.0.saturating_add(1);
        if local_owner.is_some_and(|me| me == reactor.author) {
            entry.1 = true;
        }
    }
    let mut reactions: Vec<MessageReactionSnapshot> = counts
        .into_iter()
        .map(|(emoji, (count, reacted_by_me))| MessageReactionSnapshot {
            emoji,
            count,
            reacted_by_me,
        })
        .collect();
    reactions.sort_by(|left, right| {
        right
            .reacted_by_me
            .cmp(&left.reacted_by_me)
            .then_with(|| right.count.cmp(&left.count))
            .then_with(|| left.emoji.cmp(&right.emoji))
    });
    message.reactions = reactions;
}
