use super::*;

impl AppCore {
    pub(super) fn clear_chats_and_deletions(&mut self) {
        self.cancel_all_publication_tasks();
        self.threads.clear();
        self.chat_deletions.clear();
        self.chat_read_states.clear();
        self.chat_mute_states.clear();
        self.chat_pin_states.clear();
        self.private_blocks.clear();
        self.name_approvals.clear();
        self.private_block_revision = self.private_block_revision.wrapping_add(1);
        self.pending_decrypted_delivery_acks.clear();
    }

    pub(super) fn chat_activity_is_deleted(&self, chat_id: &str, created_at: u64) -> bool {
        self.chat_deletions
            .get(chat_id)
            .is_some_and(|deleted_at| created_at <= *deleted_at)
    }

    // Explicitly reopening or sending starts after the deletion, even within
    // the same wire-clock second. Keep the cutoff to reject older history.
    pub(super) fn chat_activity_after_deletion(&self, chat_id: &str, now: u64) -> u64 {
        self.chat_deletions
            .get(chat_id)
            .map_or(now, |at| now.max(at.saturating_add(1)))
    }

    pub(super) fn delete_chat(&mut self, chat_id: &str) {
        let Some(chat_id) = self.normalize_chat_id(chat_id) else {
            return;
        };
        let group_id = parse_group_id_from_chat_id(&chat_id);
        if !self.threads.contains_key(&chat_id)
            && !group_id
                .as_ref()
                .is_some_and(|id| self.groups.contains_key(id))
        {
            return;
        }
        let deleted_at = self
            .threads
            .get(&chat_id)
            .map_or(unix_now().get(), |thread| {
                unix_now().get().max(thread.updated_at_secs)
            })
            .max(
                group_id
                    .as_ref()
                    .and_then(|id| self.groups.get(id))
                    .map_or(0, |group| group.updated_at.get()),
            );
        if self.apply_chat_deletion(&chat_id, deleted_at) {
            self.push_debug_log("chat.delete", chat_id);
            self.rebuild_persist_and_emit_state();
            self.broadcast_device_sync_snapshot();
        }
    }

    pub(super) fn apply_chat_deletion(&mut self, chat_id: &str, deleted_at: u64) -> bool {
        if self
            .chat_deletions
            .get(chat_id)
            .is_some_and(|at| *at >= deleted_at)
        {
            return false;
        }
        let keep_thread = self
            .threads
            .get(chat_id)
            .is_some_and(|thread| thread.updated_at_secs > deleted_at);
        let group_id = parse_group_id_from_chat_id(chat_id);
        let keep_group = keep_thread
            || group_id.as_ref().is_some_and(|id| {
                self.groups
                    .get(id)
                    .is_some_and(|group| group.updated_at.get() > deleted_at)
            });
        // The durable cutoff and history removal must commit together before
        // we notify siblings, otherwise a crash could resurrect deleted chats.
        if let Err(error) =
            self.app_store
                .apply_chat_deletion(chat_id, deleted_at, keep_thread, keep_group)
        {
            self.push_debug_log("storage.chat_delete.error", error.to_string());
            return false;
        }
        self.chat_deletions.insert(chat_id.to_string(), deleted_at);
        if keep_thread {
            if let Some(thread) = self.threads.get_mut(chat_id) {
                thread
                    .messages
                    .retain(|message| message.created_at_secs > deleted_at);
                thread.unread_count = thread.unread_count.min(thread.messages.len() as u64);
            }
            let retain_offer_ids = self.surviving_direct_file_offer_ids(chat_id);
            self.delete_direct_files_for_chat(chat_id, Some(&retain_offer_ids));
        } else {
            self.delete_direct_files_for_chat(chat_id, None);
            self.threads.remove(chat_id);
            self.chat_message_ttl_seconds.remove(chat_id);
            self.preferences.muted_chat_ids.retain(|id| id != chat_id);
            self.preferences
                .timed_chat_mutes
                .retain(|mute| mute.chat_id != chat_id);
            self.preferences.pinned_chat_ids.retain(|id| id != chat_id);
            self.typing_indicators
                .retain(|_, indicator| indicator.chat_id != chat_id);
            self.typing_floor_secs.remove(chat_id);
            if self.active_chat_id.as_deref() == Some(chat_id) {
                self.active_chat_id = None;
            }
            self.screen_stack.retain(|screen| match screen {
                Screen::Chat { chat_id: id } | Screen::DirectChatInfo { chat_id: id } => {
                    id != chat_id
                }
                Screen::GroupDetails { group_id: id } => group_id.as_ref() != Some(id),
                _ => true,
            });
        }
        if !keep_group {
            if let Some(id) = group_id {
                self.groups.remove(&id);
                self.group_pictures.remove(&id);
                self.sync_runtime_groups();
            }
        }
        self.mark_mobile_push_dirty();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;

    #[test]
    fn deleting_chat_removes_direct_file_records_and_staging_files() {
        let dir = tempfile::tempdir().unwrap();
        let mut core = AppCore::new(
            flume::unbounded().0,
            flume::unbounded().0,
            dir.path().to_string_lossy().into_owned(),
            Arc::new(RwLock::new(AppState::empty())),
        );
        core.preferences.nostr_relay_urls.clear();
        core.start_primary_session(Keys::generate(), Keys::generate(), false, false)
            .unwrap();

        let peer_owner = Keys::generate().public_key().to_hex();
        let now_secs = unix_now().get();
        core.ensure_thread_record(&peer_owner, now_secs);

        let transfer_id = "aa".repeat(16);
        let staging_dir = dir
            .path()
            .join("direct-files")
            .join(&transfer_id)
            .join("send");
        std::fs::create_dir_all(&staging_dir).unwrap();
        let staged_file = staging_dir.join("0-secret.txt");
        std::fs::write(&staged_file, b"sensitive").unwrap();

        let device_hex = core
            .logged_in
            .as_ref()
            .unwrap()
            .device_keys
            .public_key()
            .to_hex();
        let local_owner = core
            .logged_in
            .as_ref()
            .unwrap()
            .owner_pubkey
            .to_hex();
        let record_json = serde_json::json!({
            "chat_id": peer_owner,
            "wire": "iris-direct-file-v1:placeholder",
            "offer": {
                "id": transfer_id,
                "token": "bb".repeat(32),
                "owner": local_owner,
                "recipient": peer_owner,
                "device": device_hex,
                "caption": "",
                "expires_at_secs": now_secs + 3600,
                "files": [{ "filename": "secret.txt", "size_bytes": 9, "sha256": "cc".repeat(32) }]
            },
            "is_sender": true,
            "waiting_for_devices": false,
            "status": crate::DirectFileTransferStatus::Offered,
            "paths": [staged_file.to_string_lossy().into_owned()],
            "peer": null,
            "transferred": 0,
            "error": null
        })
        .to_string();
        core.app_store
            .shared()
            .lock()
            .unwrap()
            .execute(
                "INSERT INTO direct_file_transfers(id, record_json) VALUES(?1, ?2)",
                params![transfer_id, record_json],
            )
            .unwrap();

        assert!(core.apply_chat_deletion(&peer_owner, now_secs + 10));
        assert!(!staging_dir.exists());
        assert!(!dir.path().join("direct-files").join(&transfer_id).exists());
        let remaining: i64 = core
            .app_store
            .shared()
            .lock()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM direct_file_transfers WHERE id=?1",
                [&transfer_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(remaining, 0);
    }
}
