use super::*;

impl AppCore {
    pub(super) fn prune_expired_messages(&mut self, now_secs: u64) -> usize {
        let (loaded_removed, emptied_chats, loaded_expired_unread) =
            self.prune_loaded_expired_messages(now_secs);
        let (stored_removed, rehydrate_chats, min_delay) = match self
            .app_store
            .delete_expired_messages_with_details(now_secs)
        {
            Ok(stored) => {
                let mut rehydrate = emptied_chats;
                for (chat_id, update) in &stored.affected_chats {
                    let already_deducted = loaded_expired_unread.get(chat_id);
                    let extra_unread_expired = update
                        .expired_unread_ids
                        .iter()
                        .filter(|id| !already_deducted.is_some_and(|set| set.contains(id.as_str())))
                        .count() as u64;
                    let db_expired_set: HashSet<&str> = update
                        .expired_unread_ids
                        .iter()
                        .map(String::as_str)
                        .collect();
                    let had_memory_only_expired = already_deducted.is_some_and(|set| {
                        set.iter().any(|id| !db_expired_set.contains(id.as_str()))
                    });
                    if let Some(thread) = self.threads.get_mut(chat_id) {
                        thread.unread_count =
                            thread.unread_count.saturating_sub(extra_unread_expired);
                        if thread.messages.is_empty() {
                            if let Some(latest) = update.latest_message_at_secs {
                                thread.updated_at_secs = latest;
                                if !rehydrate.iter().any(|existing| existing == chat_id) {
                                    rehydrate.push(chat_id.clone());
                                }
                            }
                        }
                        if had_memory_only_expired && thread.unread_count != update.remaining_unread
                        {
                            let _ = self
                                .app_store
                                .sync_thread_unread_count(chat_id, thread.unread_count);
                        }
                    }
                }
                for chat_id in loaded_expired_unread.keys() {
                    if !stored.affected_chats.contains_key(chat_id) {
                        if let Some(thread) = self.threads.get(chat_id) {
                            let _ = self
                                .app_store
                                .sync_thread_unread_count(chat_id, thread.unread_count);
                        }
                    }
                }
                (stored.deleted, rehydrate, Duration::ZERO)
            }
            Err(error) => {
                self.push_debug_log("storage.messages.expire.error", error.to_string());
                for chat_id in loaded_expired_unread.keys() {
                    if let Some(thread) = self.threads.get(chat_id) {
                        let _ = self
                            .app_store
                            .sync_thread_unread_count(chat_id, thread.unread_count);
                    }
                }
                (0, emptied_chats, Duration::from_secs(1))
            }
        };
        if !rehydrate_chats.is_empty() {
            let hidden_group_authors_json = self.current_hidden_group_authors_json();
            let intervals_json = self.current_blocked_intervals_json();
            for chat_id in rehydrate_chats {
                let preserved_unread = self
                    .threads
                    .get(&chat_id)
                    .map(|thread| thread.unread_count)
                    .unwrap_or(0);
                let hidden_for_chat = is_group_chat_id(&chat_id)
                    .then_some(hidden_group_authors_json.as_deref())
                    .flatten();
                self.hydrate_thread_from_storage_with_visibility(
                    &chat_id,
                    hidden_for_chat,
                    intervals_json.as_deref(),
                    false,
                );
                let visible_updated_at = self
                    .threads
                    .get(&chat_id)
                    .map(|thread| self.thread_visible_updated_at_secs(thread));
                if let Some(thread) = self.threads.get_mut(&chat_id) {
                    thread.unread_count = preserved_unread;
                    if let Some(updated_at) = visible_updated_at {
                        if updated_at > 0 || thread.messages.is_empty() {
                            thread.updated_at_secs = updated_at;
                        }
                    }
                }
            }
        }
        if loaded_removed > 0 || stored_removed > 0 {
            self.rebuild_typing_floor_from_threads();
        }
        self.schedule_next_message_expiry_with_min_delay(min_delay);
        loaded_removed.max(stored_removed)
    }

    pub(super) fn schedule_next_message_expiry(&mut self) {
        self.schedule_next_message_expiry_with_min_delay(Duration::ZERO);
    }

    fn schedule_next_message_expiry_with_min_delay(&mut self, min_delay: Duration) {
        self.timers.message_expiry = self.timers.message_expiry.wrapping_add(1);
        let token = self.timers.message_expiry;
        let now = unix_now().get();
        let next_loaded = self.next_loaded_message_expiration();
        let next_stored = match self.app_store.next_message_expiration() {
            Ok(expires_at) => expires_at,
            Err(error) => {
                self.push_debug_log("storage.messages.expire.next.error", error.to_string());
                None
            }
        };
        let next = next_loaded.into_iter().chain(next_stored).min();
        let Some(expires_at_secs) = next else {
            return;
        };

        let tx = self.core_sender.clone();
        let delay = Duration::from_secs(expires_at_secs.saturating_sub(now)).max(min_delay);
        self.runtime.spawn(async move {
            if !delay.is_zero() {
                sleep(delay).await;
            }
            let _ = tx.send(CoreMsg::Internal(Box::new(
                InternalEvent::PruneExpiredMessages { token },
            )));
        });
    }

    pub(super) fn handle_prune_expired_messages(&mut self, token: u64) {
        if token != self.timers.message_expiry {
            return;
        }
        let removed = self.prune_expired_messages(unix_now().get());
        if removed == 0 {
            return;
        }

        self.rebuild_persist_and_emit_state();
    }

    fn prune_loaded_expired_messages(
        &mut self,
        now_secs: u64,
    ) -> (usize, Vec<String>, BTreeMap<String, HashSet<String>>) {
        let mut removed = 0;
        let mut emptied_chats = Vec::new();
        let mut loaded_expired_unread = BTreeMap::new();
        for (chat_id, thread) in &mut self.threads {
            let expired_unread_ids: HashSet<String> = thread
                .messages
                .iter()
                .rev()
                .filter(|message| {
                    !message.is_outgoing
                        && !matches!(message.delivery, DeliveryState::Seen)
                        && !message.deleted_for_everyone
                })
                // The badge covers only the latest unread messages. Older
                // Received rows can already have had their badges cleared.
                .take(usize::try_from(thread.unread_count).unwrap_or(usize::MAX))
                .filter(|message| message_is_expired(message, now_secs))
                .map(|message| message.id.clone())
                .collect();
            let original_len = thread.messages.len();
            thread
                .messages
                .retain(|message| !message_is_expired(message, now_secs));
            let removed_from_thread = original_len.saturating_sub(thread.messages.len());
            if removed_from_thread == 0 {
                continue;
            }

            removed += removed_from_thread;
            thread.unread_count = thread
                .unread_count
                .saturating_sub(expired_unread_ids.len() as u64);
            if !expired_unread_ids.is_empty() {
                loaded_expired_unread.insert(chat_id.clone(), expired_unread_ids);
            }
            if let Some(last_message) = thread.messages.last() {
                thread.updated_at_secs = last_message.created_at_secs;
            } else {
                emptied_chats.push(chat_id.clone());
            }
        }
        (removed, emptied_chats, loaded_expired_unread)
    }

    fn next_loaded_message_expiration(&self) -> Option<u64> {
        self.threads
            .values()
            .flat_map(|thread| thread.messages.iter())
            .filter_map(|message| message.expires_at_secs)
            .min()
    }

    fn rebuild_typing_floor_from_threads(&mut self) {
        self.typing_floor_secs = self
            .threads
            .iter()
            .filter_map(|(chat_id, thread)| {
                thread
                    .messages
                    .last()
                    .map(|message| (chat_id.clone(), message.created_at_secs))
            })
            .collect();
    }
}

fn message_is_expired(message: &ChatMessageSnapshot, now_secs: u64) -> bool {
    message
        .expires_at_secs
        .is_some_and(|expires_at_secs| expires_at_secs <= now_secs)
}
