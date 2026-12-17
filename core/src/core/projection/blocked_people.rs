use super::*;

impl AppCore {
    pub(in crate::core) fn message_is_hidden(
        &self,
        chat_id: &str,
        message: &ChatMessageSnapshot,
    ) -> bool {
        if !matches!(message.kind, ChatMessageKind::User) || message.is_outgoing {
            return false;
        }
        let author_hidden = message
            .author_owner_pubkey_hex
            .as_deref()
            .is_some_and(|owner| {
                !self.block_allows_history(chat_id, owner, message.created_at_secs)
                    || (is_group_chat_id(chat_id)
                        && self.preferences.hide_blocked_group_messages
                        && self.is_owner_blocked(owner))
            });
        author_hidden
            || (!is_group_chat_id(chat_id)
                && !self.block_allows_history(chat_id, chat_id, message.created_at_secs))
    }

    pub(in crate::core) fn thread_visible_updated_at_secs(&self, thread: &ThreadRecord) -> u64 {
        let last_visible = thread.messages.iter().rev().find(|message| {
            !self.is_live_call_history(message) && !self.message_is_hidden(&thread.chat_id, message)
        });
        let has_hidden = thread
            .messages
            .iter()
            .any(|message| self.message_is_hidden(&thread.chat_id, message));
        let direct_timestamp_blocked = !is_group_chat_id(&thread.chat_id)
            && !self.block_allows_history(&thread.chat_id, &thread.chat_id, thread.updated_at_secs);
        if has_hidden || direct_timestamp_blocked {
            last_visible.map_or(0, |message| message.created_at_secs)
        } else {
            thread.updated_at_secs
        }
    }

    pub(in crate::core) fn thread_visible_unread_count(&self, thread: &ThreadRecord) -> u64 {
        if !is_group_chat_id(&thread.chat_id) && self.is_owner_blocked(&thread.chat_id) {
            return 0;
        }
        if thread.unread_count == 0 {
            return 0;
        }
        if self.preferences.blocked_owner_pubkeys.is_empty() && self.private_blocks.is_empty() {
            return thread.unread_count;
        }
        let mut loaded_unread: u64 = 0;
        let mut visible_loaded_unread: u64 = 0;
        for message in &thread.messages {
            if !message.is_outgoing
                && message.delivery != DeliveryState::Seen
                && !message.deleted_for_everyone
            {
                loaded_unread = loaded_unread.saturating_add(1);
                if !self.message_is_hidden(&thread.chat_id, message) {
                    visible_loaded_unread = visible_loaded_unread.saturating_add(1);
                }
            }
        }
        if loaded_unread >= thread.unread_count {
            // All unread rows are loaded: cap at visible unread rows without
            // double-subtracting hidden messages already excluded from unread_count.
            thread.unread_count.min(visible_loaded_unread)
        } else {
            // More unread rows exist in SQLite than are loaded in memory.
            // Visibility changes reconcile `thread.unread_count` against SQLite
            // directly, so avoid double-subtracting loaded hidden rows here.
            thread.unread_count
        }
    }

    pub(super) fn message_visibility_revision(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hash = std::collections::hash_map::DefaultHasher::new();
        self.block_visibility_revision().hash(&mut hash);
        self.preferences.hide_blocked_group_messages.hash(&mut hash);
        self.preferences.blocked_owner_pubkeys.hash(&mut hash);
        hash.finish()
    }

    pub(super) fn blocked_people_snapshot(&self) -> Vec<crate::FollowedUserSearchResult> {
        let mut people = self
            .preferences
            .blocked_owner_pubkeys
            .iter()
            .filter_map(|owner| {
                let key = PublicKey::from_hex(owner).ok()?;
                let user_id = key.to_bech32().ok()?;
                Some(crate::FollowedUserSearchResult {
                    owner_pubkey_hex: key.to_hex(),
                    display_label: self.owner_display_label(owner),
                    profile_label: self.owner_profile_name(owner),
                    user_id,
                    picture_url: None,
                    about: None,
                    social_connection: None,
                })
            })
            .collect::<Vec<_>>();
        people.sort_by(|left, right| {
            left.display_label
                .to_lowercase()
                .cmp(&right.display_label.to_lowercase())
                .then_with(|| left.owner_pubkey_hex.cmp(&right.owner_pubkey_hex))
        });
        people
    }
}
