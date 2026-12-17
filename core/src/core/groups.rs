use super::*;
use std::sync::atomic::{AtomicU64, Ordering};

pub(in crate::core) const GROUP_INVITE_JOIN_NOTICE_KIND: u32 = 10463;
const GROUP_MEMBER_ADDED_SUFFIX: &str = " was added to the group";
const GROUP_MEMBER_JOINED_VIA_INVITE_SUFFIX: &str = " joined via invite link";
const PENDING_INVITE_JOIN_PREFIX: &str = "pending-invite:";
const MAX_PENDING_INVITE_JOIN_NOTICES: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum GroupMemberAddSource {
    DirectAdd,
    InviteLink,
}

impl AppCore {
    pub(super) fn create_group(&mut self, name: &str, member_inputs: &[String]) {
        self.create_group_inner(name, member_inputs, None);
    }

    pub(super) fn create_group_with_picture(
        &mut self,
        name: &str,
        member_inputs: &[String],
        picture_file_path: &str,
        picture_filename: &str,
    ) {
        self.create_group_inner(
            name,
            member_inputs,
            Some((picture_file_path.to_string(), picture_filename.to_string())),
        );
    }

    fn create_group_inner(
        &mut self,
        name: &str,
        member_inputs: &[String],
        picture: Option<(String, String)>,
    ) {
        if self.logged_in.is_none() {
            self.state.toast = Some("Create or restore a profile first.".to_string());
            self.emit_state();
            return;
        }
        if !self.can_use_chats() {
            self.state.toast = Some(chat_unavailable_message(self.logged_in.as_ref()).to_string());
            self.emit_state();
            return;
        }

        let trimmed_name = name.trim();
        if trimmed_name.is_empty() {
            self.state.toast = Some("Group name is required.".to_string());
            self.emit_state();
            return;
        }

        let Some(local_owner) = self
            .logged_in
            .as_ref()
            .map(|logged_in| logged_in.owner_pubkey)
        else {
            return;
        };
        let member_owners = match parse_owner_inputs(member_inputs, local_owner) {
            Ok(member_owners) => member_owners,
            Err(error) => {
                self.state.toast = Some(error.to_string());
                self.emit_state();
                return;
            }
        };

        self.state.busy.creating_group = true;
        self.emit_state();

        let now = unix_now();
        let result = self
            .protocol_engine
            .as_mut()
            .map(|engine| engine.create_group(trimmed_name.to_string(), member_owners, now));

        match result {
            Some(Ok(result)) => {
                self.process_protocol_engine_effects(result.effects);
                let Some(group) = result.snapshot else {
                    self.state.toast = Some("Group could not be created.".to_string());
                    self.state.busy.creating_group = false;
                    self.rebuild_persist_and_emit_state();
                    return;
                };
                let chat_id = group_chat_id(&group.group_id);
                self.apply_group_roster_snapshot(group.clone(), now.get());
                self.active_chat_id = Some(chat_id.clone());
                self.screen_stack = vec![Screen::Chat { chat_id }];
                self.apply_group_metadata_notice(None, &group);
                self.publish_group_roster_fact(&group);
                self.request_protocol_subscription_refresh();
                self.schedule_tracked_peer_catch_up(Duration::from_secs(
                    RESUBSCRIBE_CATCH_UP_DELAY_SECS,
                ));
                if let Some((file_path, filename)) = picture {
                    self.begin_group_picture_upload(&group.group_id, &file_path, &filename);
                }
            }
            Some(Err(error)) => self.state.toast = Some(error.to_string()),
            None => self.state.toast = Some("Protocol engine is not ready.".to_string()),
        }

        self.state.busy.creating_group = false;
        self.rebuild_persist_and_emit_state();
    }

    pub(super) fn update_group_name(&mut self, group_id: &str, name: &str) {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            self.state.toast = Some("Group name is required.".to_string());
            self.emit_state();
            return;
        }

        self.state.busy.updating_group = true;
        self.emit_state();
        let previous = self.groups.get(group_id).cloned();
        let result = self
            .protocol_engine
            .as_mut()
            .map(|engine| engine.update_group_name(group_id, trimmed.to_string()));

        match result {
            Some(Ok(result)) => {
                self.process_protocol_engine_effects(result.effects);
                if let Some(snapshot) = result.snapshot {
                    self.apply_local_group_snapshot(previous.as_ref(), snapshot, "group.rename")
                }
            }
            Some(Err(error)) => self.state.toast = Some(error.to_string()),
            None => {}
        }
        self.state.busy.updating_group = false;
        self.rebuild_persist_and_emit_state();
    }

    pub(super) fn update_group_picture(&mut self, group_id: &str, file_path: &str, filename: &str) {
        self.begin_group_picture_upload(group_id, file_path, filename);
    }

    fn begin_group_picture_upload(&mut self, group_id: &str, file_path: &str, filename: &str) {
        let group_id = group_id.trim();
        if group_id.is_empty() || !self.groups.contains_key(group_id) {
            self.state.toast = Some("Group was not found.".to_string());
            self.emit_state();
            return;
        }
        if self.state.busy.uploading_attachment {
            self.state.toast = Some("Attachment upload already in progress.".to_string());
            self.emit_state();
            return;
        }
        let Some(logged_in) = self.logged_in.as_ref() else {
            self.state.toast = Some("Create or restore a profile first.".to_string());
            self.emit_state();
            return;
        };
        if !self.can_use_chats() {
            self.state.toast = Some(chat_unavailable_message(self.logged_in.as_ref()).to_string());
            self.emit_state();
            return;
        }
        let path = PathBuf::from(file_path.trim());
        if !path.is_file() {
            self.state.toast = Some("Group photo was not found.".to_string());
            self.emit_state();
            return;
        }
        let filename = attachment_upload::display_filename(filename, &path);
        // Sniff the type from a prefix; the upload itself streams the file.
        let opened = fs::File::open(&path).and_then(|file| {
            let len = file.metadata()?.len();
            let mut prefix = Vec::with_capacity(16);
            std::io::Read::read_to_end(&mut std::io::Read::take(file, 16), &mut prefix)?;
            Ok((len, prefix))
        });
        let Ok((total_bytes, prefix)) = opened else {
            self.state.toast = Some("Group photo could not be opened.".to_string());
            self.emit_state();
            return;
        };
        if total_bytes == 0 || !attachment_upload::looks_like_image(&path, &prefix) {
            self.state.toast = Some("Group photo must be an image.".to_string());
            self.emit_state();
            return;
        }
        let upload_keys = logged_in
            .owner_keys
            .as_ref()
            .unwrap_or(&logged_in.device_keys);
        let secret_hex = upload_keys.secret_key().to_secret_hex();
        let sender = self.core_sender.clone();
        let group_id = group_id.to_string();
        self.push_debug_log(
            "group.picture.upload.start",
            format!("group_id={group_id} filename={filename} bytes={total_bytes}"),
        );
        self.state.busy.uploading_attachment = true;
        self.state.busy.upload_progress = Some(crate::state::UploadProgress {
            bytes_uploaded: 0,
            total_bytes,
        });
        self.rebuild_state();
        self.emit_state();
        self.runtime.spawn(async move {
            let progress = Arc::new(AtomicU64::new(0));
            let progress_sender = sender.clone();
            let progress_counter = progress.clone();
            let progress_handle = tokio::spawn(async move {
                let mut last_reported: u64 = u64::MAX;
                loop {
                    tokio::time::sleep(Duration::from_millis(120)).await;
                    let current = progress_counter.load(Ordering::Relaxed);
                    if current == last_reported {
                        continue;
                    }
                    last_reported = current;
                    let _ = progress_sender.send(CoreMsg::Internal(Box::new(
                        InternalEvent::AttachmentUploadProgress {
                            store_id: 0,
                            bytes_uploaded: current,
                            total_bytes,
                        },
                    )));
                }
            });
            let result = attachment_upload::upload_file_to_hashtree(
                &secret_hex,
                &path,
                Some(progress.clone()),
            )
            .await
            .map(|nhash| format!("htree://{}", format_file_link(&nhash, &filename)))
            .map_err(|error| error.to_string());
            progress_handle.abort();
            let _ = sender.send(CoreMsg::Internal(Box::new(
                InternalEvent::GroupPictureUploadFinished { group_id, result },
            )));
        });
    }

    pub(super) fn handle_group_picture_upload_finished(
        &mut self,
        group_id: String,
        result: Result<String, String>,
    ) {
        self.state.busy.uploading_attachment = false;
        self.state.busy.upload_progress = None;
        match result {
            Ok(picture_url) => {
                self.push_debug_log(
                    "group.picture.upload.ok",
                    format!("group_id={group_id} url={picture_url}"),
                );
                self.set_group_picture(&group_id, Some(picture_url));
            }
            Err(error) => {
                self.push_debug_log("group.picture.upload.error", error);
                self.state.toast = Some("Group photo upload failed.".to_string());
                self.emit_state();
            }
        }
    }

    /// Single entry point for picture mutations: drives the ndr `update_picture`
    /// admin API, which fans the change out in the same revisioned metadata
    /// snapshot as name/membership (so new joiners and out-of-sync members get
    /// it for free). `Some(url)` sets, `None` clears.
    pub(super) fn set_group_picture(&mut self, group_id: &str, picture_url: Option<String>) {
        let trimmed = picture_url
            .map(|url| url.trim().to_string())
            .filter(|url| !url.is_empty());
        let previous = self.groups.get(group_id).cloned();
        let result = self
            .protocol_engine
            .as_mut()
            .map(|engine| engine.update_group_picture(group_id, trimmed));
        match result {
            Some(Ok(result)) => {
                self.process_protocol_engine_effects(result.effects);
                if let Some(snapshot) = result.snapshot {
                    self.apply_local_group_snapshot(previous.as_ref(), snapshot, "group.picture");
                }
            }
            Some(Err(error)) => self.state.toast = Some(error.to_string()),
            None => self.state.toast = Some("Protocol engine is not ready.".to_string()),
        }
        self.rebuild_persist_and_emit_state();
    }

    /// Same shape as `set_group_picture`, but for the group's free-text
    /// description (Signal calls this the group description; we use "about"
    /// to mirror per-user profile vocabulary).
    pub(super) fn set_group_about(&mut self, group_id: &str, about: Option<String>) {
        let trimmed = about
            .map(|text| text.trim().to_string())
            .filter(|text| !text.is_empty());
        let previous = self.groups.get(group_id).cloned();
        let result = self
            .protocol_engine
            .as_mut()
            .map(|engine| engine.update_group_about(group_id, trimmed));
        match result {
            Some(Ok(result)) => {
                self.process_protocol_engine_effects(result.effects);
                if let Some(snapshot) = result.snapshot {
                    self.apply_local_group_snapshot(previous.as_ref(), snapshot, "group.about");
                }
            }
            Some(Err(error)) => self.state.toast = Some(error.to_string()),
            None => self.state.toast = Some("Protocol engine is not ready.".to_string()),
        }
        self.rebuild_persist_and_emit_state();
    }

    pub(super) fn add_group_members(&mut self, group_id: &str, member_inputs: &[String]) {
        let Some(local_owner) = self
            .logged_in
            .as_ref()
            .map(|logged_in| logged_in.owner_pubkey)
        else {
            return;
        };
        let member_owners = match parse_owner_inputs(member_inputs, local_owner) {
            Ok(member_owners) if !member_owners.is_empty() => member_owners,
            Ok(_) => return,
            Err(error) => {
                self.state.toast = Some(error.to_string());
                self.emit_state();
                return;
            }
        };

        self.state.busy.updating_group = true;
        self.emit_state();
        let previous = self.groups.get(group_id).cloned();
        let result = self
            .protocol_engine
            .as_mut()
            .map(|engine| engine.add_group_members(group_id, member_owners));
        match result {
            Some(Ok(result)) => {
                self.process_protocol_engine_effects(result.effects);
                if let Some(snapshot) = result.snapshot {
                    self.apply_local_group_snapshot(
                        previous.as_ref(),
                        snapshot,
                        "group.add_members",
                    );
                }
            }
            Some(Err(error)) => self.state.toast = Some(error.to_string()),
            None => self.state.toast = Some("Protocol engine is not ready.".to_string()),
        }
        // Picture and about now travel inside the same metadata snapshot
        // (ndr >=0.0.144), so adding members propagates them automatically —
        // no separate rebroadcast needed.
        self.state.busy.updating_group = false;
        self.rebuild_persist_and_emit_state();
    }

    pub(super) fn set_group_admin(
        &mut self,
        group_id: &str,
        owner_pubkey_hex: &str,
        is_admin: bool,
    ) {
        let Ok(owner) = parse_owner_input(owner_pubkey_hex) else {
            self.state.toast = Some("Invalid member key.".to_string());
            self.emit_state();
            return;
        };
        let previous = self.groups.get(group_id).cloned();
        let result = self
            .protocol_engine
            .as_mut()
            .map(|engine| engine.set_group_admin(group_id, owner, is_admin));
        match result {
            Some(Ok(result)) => {
                self.process_protocol_engine_effects(result.effects);
                if let Some(snapshot) = result.snapshot {
                    self.apply_local_group_snapshot(
                        previous.as_ref(),
                        snapshot,
                        if is_admin {
                            "group.add_admin"
                        } else {
                            "group.remove_admin"
                        },
                    );
                }
            }
            Some(Err(error)) => self.state.toast = Some(error.to_string()),
            None => self.state.toast = Some("Protocol engine is not ready.".to_string()),
        }
        self.rebuild_persist_and_emit_state();
    }

    pub(super) fn remove_group_member(&mut self, group_id: &str, owner_pubkey_hex: &str) {
        let Ok(owner) = parse_owner_input(owner_pubkey_hex) else {
            self.state.toast = Some("Invalid member key.".to_string());
            self.emit_state();
            return;
        };
        let previous = self.groups.get(group_id).cloned();
        let result = self
            .protocol_engine
            .as_mut()
            .map(|engine| engine.remove_group_member(group_id, owner));
        match result {
            Some(Ok(result)) => {
                self.process_protocol_engine_effects(result.effects);
                if let Some(snapshot) = result.snapshot {
                    self.apply_local_group_snapshot(
                        previous.as_ref(),
                        snapshot,
                        "group.remove_member",
                    )
                }
            }
            Some(Err(error)) => self.state.toast = Some(error.to_string()),
            None => self.state.toast = Some("Protocol engine is not ready.".to_string()),
        }
        self.rebuild_persist_and_emit_state();
    }

    pub(super) fn apply_local_group_snapshot(
        &mut self,
        previous: Option<&GroupSnapshot>,
        group: GroupSnapshot,
        debug_category: &'static str,
    ) {
        self.apply_local_group_snapshot_with_add_source(
            previous,
            group,
            debug_category,
            GroupMemberAddSource::DirectAdd,
        );
    }

    pub(super) fn apply_local_group_snapshot_with_add_source(
        &mut self,
        previous: Option<&GroupSnapshot>,
        group: GroupSnapshot,
        debug_category: &'static str,
        add_source: GroupMemberAddSource,
    ) {
        self.apply_group_roster_snapshot(group.clone(), unix_now().get());
        self.push_debug_log(debug_category, group.group_id.clone());
        self.apply_group_metadata_notice_with_add_source(previous, &group, add_source);
        self.replay_pending_group_invite_join_notices(&group.group_id, group.revision);
        self.publish_group_roster_fact(&group);
        self.request_protocol_subscription_refresh();
        self.broadcast_device_sync_snapshot();
    }

    pub(super) fn apply_group_roster_snapshot(
        &mut self,
        mut group: GroupSnapshot,
        updated_at_secs: u64,
    ) -> bool {
        group.created_at = NdrUnixSeconds(clamp_safe_unix_secs(group.created_at.get()));
        group.updated_at = NdrUnixSeconds(clamp_safe_unix_secs(group.updated_at.get()));
        let updated_at_secs = clamp_safe_unix_secs(updated_at_secs);
        if self.chat_activity_is_deleted(&group_chat_id(&group.group_id), group.updated_at.get())
            || self.groups.get(&group.group_id).is_some_and(|current| {
                current.revision > group.revision
                    || (current.revision == group.revision && current.updated_at > group.updated_at)
                    || self.group_snapshot_restores_removed_member(current, &group)
            })
        {
            return false;
        }
        self.apply_group_snapshot_to_threads(&group, updated_at_secs);
        let group_id = group.group_id.clone();
        let members = group.members.clone();
        self.groups.insert(group_id.clone(), group);
        self.handle_group_call_roster_changed(&group_id, &members);
        self.discard_removed_group_publications();
        true
    }

    pub(super) fn apply_group_snapshot_to_threads(
        &mut self,
        group: &GroupSnapshot,
        updated_at_secs: u64,
    ) {
        self.ensure_thread_record(&group_chat_id(&group.group_id), updated_at_secs);
    }

    pub(super) fn apply_group_decrypted_event(&mut self, event: GroupIncomingEvent) -> bool {
        self.apply_group_decrypted_event_from_outer(event, None)
    }

    pub(super) fn apply_group_decrypted_event_from_outer(
        &mut self,
        event: GroupIncomingEvent,
        source_event_id: Option<String>,
    ) -> bool {
        self.mark_mobile_push_dirty();
        match event {
            GroupIncomingEvent::MetadataUpdated(mut group) => {
                let now = unix_now().get();
                let clamped_updated_at = group.updated_at.get().min(now.saturating_add(300));
                group.updated_at = NdrUnixSeconds(clamped_updated_at);
                group.created_at = NdrUnixSeconds(clamp_safe_unix_secs(group.created_at.get()));
                if self.chat_activity_is_deleted(
                    &group_chat_id(&group.group_id),
                    clamped_updated_at,
                ) {
                    return true;
                }
                let previous = self.groups.get(&group.group_id).cloned();
                if !self.apply_group_roster_snapshot(
                    group.clone(),
                    now.max(clamped_updated_at),
                ) {
                    return true;
                }
                self.apply_group_metadata_notice(previous.as_ref(), &group);
                self.replay_pending_group_invite_join_notices(&group.group_id, group.revision);
            }
            GroupIncomingEvent::Message(message) => {
                let chat_id = group_chat_id(&message.group_id);
                let Ok(sender_owner) = PublicKey::from_slice(&message.sender_owner.to_bytes())
                else {
                    return true;
                };
                let body = String::from_utf8_lossy(&message.body).to_string();
                if let Some(runtime_rumor) = parse_runtime_rumor(&body) {
                    let sender_device = message
                        .sender_device
                        .and_then(|device| PublicKey::from_slice(&device.to_bytes()).ok());
                    return self.apply_group_runtime_rumor(
                        &chat_id,
                        sender_owner,
                        sender_device,
                        runtime_rumor,
                        source_event_id,
                    );
                }
                let reason = if looks_like_runtime_rumor(&body) {
                    "invalid_runtime_rumor"
                } else {
                    "not_runtime_rumor"
                };
                self.push_debug_log(
                    "group.message.decode.skip",
                    format!(
                        "chat_id={chat_id} sender_owner={} bytes={} reason={reason}",
                        sender_owner.to_hex(),
                        message.body.len()
                    ),
                );
            }
            GroupIncomingEvent::SenderKeyRepairRequested(_) => {}
        }
        true
    }

    fn apply_group_runtime_rumor(
        &mut self,
        chat_id: &str,
        sender_owner: PublicKey,
        sender_device: Option<PublicKey>,
        runtime_rumor: RuntimeRumor,
        source_event_id: Option<String>,
    ) -> bool {
        if !self.runtime_rumor_pubkey_matches_authenticated_sender(
            sender_owner,
            sender_device,
            runtime_rumor.pubkey,
        ) {
            self.push_debug_log(
                "group.runtime_rumor.sender_mismatch",
                format!(
                    "chat_id={chat_id} sender_owner={} rumor_pubkey={}",
                    sender_owner.to_hex(),
                    runtime_rumor.pubkey.to_hex()
                ),
            );
            return true;
        }
        let created_at_secs = clamp_safe_unix_secs(runtime_rumor.created_at_secs);
        if (self.is_owner_blocked(&sender_owner.to_hex())
            || !self.block_allows_history(chat_id, &sender_owner.to_hex(), created_at_secs))
            && matches!(
                runtime_rumor.kind,
                CHAT_MESSAGE_KIND
                    | REACTION_KIND
                    | TYPING_KIND
                    | RECEIPT_KIND
                    | CHAT_SETTINGS_KIND
                    | GROUP_INVITE_JOIN_NOTICE_KIND
                    | MESSAGE_EDIT_KIND
                    | MESSAGE_DELETE_KIND
            )
        {
            return true;
        }
        let local_owner = self
            .logged_in
            .as_ref()
            .map(|logged_in| logged_in.owner_pubkey);
        let is_outgoing = local_owner.is_some_and(|local_owner| sender_owner == local_owner);
        if is_outgoing && matches!(runtime_rumor.kind, MESSAGE_EDIT_KIND | MESSAGE_DELETE_KIND) {
            return true;
        }
        let expires_at_secs = message_expiration_from_tags(runtime_rumor.tags.iter());
        let inner_event_id = runtime_rumor.id.clone();
        if !self.capture_device_sync_control(
            chat_id,
            &inner_event_id,
            &sender_owner.to_hex(),
            created_at_secs,
            runtime_rumor.kind,
            &runtime_rumor.content,
            &runtime_rumor.tags,
        ) {
            return runtime_rumor.kind != MESSAGE_EDIT_KIND
                && runtime_rumor.kind != MESSAGE_DELETE_KIND;
        }
        match runtime_rumor.kind {
            CHAT_MESSAGE_KIND => {
                let receipt_message_id = inner_event_id.clone();
                self.apply_runtime_text_message(
                    sender_owner,
                    Some(chat_id.to_string()),
                    runtime_rumor.content,
                    created_at_secs,
                    expires_at_secs,
                    Some(inner_event_id.clone()),
                    source_event_id.or(Some(inner_event_id)),
                );
                if !is_outgoing
                    && self.preferences.send_read_receipts
                    && !self.thread_is_message_request(chat_id)
                {
                    self.queue_delivered_receipt(chat_id, receipt_message_id);
                }
            }
            REACTION_KIND => {
                for message_id in message_ids_from_tags(runtime_rumor.tags.iter()) {
                    self.project_device_sync_reaction_target(
                        chat_id,
                        &message_id,
                        &sender_owner.to_hex(),
                        &runtime_rumor.content,
                    );
                }
            }
            RECEIPT_KIND => {
                let delivery = match runtime_rumor.content.as_str() {
                    "seen" => DeliveryState::Seen,
                    _ => DeliveryState::Received,
                };
                if is_outgoing && matches!(delivery, DeliveryState::Seen) {
                    self.apply_own_read_state_tag(chat_id, &runtime_rumor.tags);
                }
                self.apply_receipt_to_messages(
                    chat_id,
                    &message_ids_from_tags(runtime_rumor.tags.iter()),
                    delivery,
                    is_outgoing,
                    Some(&sender_owner.to_hex()),
                );
            }
            TYPING_KIND if !is_outgoing => {
                self.apply_typing_event(
                    chat_id.to_string(),
                    sender_owner.to_hex(),
                    created_at_secs,
                    expires_at_secs,
                );
            }
            CHAT_SETTINGS_KIND => {
                let actor = self.owner_display_label(&sender_owner.to_hex());
                self.apply_chat_settings_control(
                    chat_id,
                    &actor,
                    chat_settings_ttl_seconds(&runtime_rumor.content),
                    created_at_secs,
                );
            }
            GROUP_INVITE_JOIN_NOTICE_KIND => {
                self.apply_group_invite_join_notice(chat_id, sender_owner, &runtime_rumor.content);
            }
            calls::group::GROUP_CALL_SIGNAL_KIND => {
                self.handle_group_call_signal(
                    chat_id,
                    sender_owner,
                    &runtime_rumor.content,
                    expires_at_secs,
                );
            }
            _ => {}
        }
        true
    }

    pub(super) fn send_group_invite_join_notice(
        &mut self,
        group_id: &str,
        member: PublicKey,
        revision: u64,
    ) {
        let content = serde_json::json!({
            "v": 1,
            "member": member.to_hex(),
            "revision": revision,
        })
        .to_string();
        self.send_group_event(
            &group_chat_id(group_id),
            GROUP_INVITE_JOIN_NOTICE_KIND,
            &content,
            Vec::new(),
            None,
        );
    }

    pub(super) fn apply_group_invite_join_notice(
        &mut self,
        chat_id: &str,
        sender_owner: PublicKey,
        content: &str,
    ) {
        self.apply_group_invite_join_notice_inner(chat_id, sender_owner, content, true);
    }

    fn apply_group_invite_join_notice_inner(
        &mut self,
        chat_id: &str,
        sender_owner: PublicKey,
        content: &str,
        allow_buffer: bool,
    ) {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Notice {
            v: u8,
            member: String,
            revision: u64,
        }
        if content.len() > 512 || self.is_owner_blocked(&sender_owner.to_hex()) {
            return;
        }
        let Ok(notice) = serde_json::from_str::<Notice>(content) else {
            return;
        };
        if notice.v != 1 || notice.revision == 0 {
            return;
        }
        let Ok(member_pk) = PublicKey::from_hex(&notice.member) else {
            return;
        };
        let Some(group_id) = parse_group_id_from_chat_id(chat_id) else {
            return;
        };
        let member_hex = member_pk.to_hex();
        let sender_ndr = NdrOwnerPubkey::from_bytes(sender_owner.to_bytes());
        let member_ndr = NdrOwnerPubkey::from_bytes(member_pk.to_bytes());
        let should_buffer = match self.groups.get(&group_id) {
            None => allow_buffer,
            Some(group) => {
                allow_buffer
                    && (notice.revision > group.revision
                        || (notice.revision == group.revision
                            && !group.members.contains(&member_ndr)))
            }
        };
        if should_buffer {
            let sender_hex = sender_owner.to_hex();
            if !self.is_owner_blocked(&sender_hex) {
                self.buffer_pending_group_invite_join_notice(
                    &group_id,
                    &member_hex,
                    notice.revision,
                    &sender_hex,
                );
            }
            return;
        }
        let Some(group) = self.groups.get(&group_id) else {
            return;
        };
        if !group.admins.contains(&sender_ndr)
            || !group.members.contains(&member_ndr)
            || notice.revision > group.revision
        {
            return;
        }
        let is_local_member = self
            .logged_in
            .as_ref()
            .is_some_and(|local| local.owner_pubkey == member_pk);
        if is_local_member {
            if group.created_by == member_ndr {
                return;
            }
            let mut handled_in_memory = false;
            let mut updated_row: Option<(String, String)> = None;
            if let Some(thread) = self.threads.get_mut(chat_id) {
                for message in thread.messages.iter_mut().rev() {
                    if message.kind != ChatMessageKind::System || message.author != "Iris" {
                        continue;
                    }
                    if message.body.starts_with("Group created: ")
                        || (message.system_notice_owner_pubkey_hex.as_deref()
                            == Some(member_hex.as_str())
                            && message.body.ends_with(GROUP_MEMBER_ADDED_SUFFIX))
                    {
                        message.body = "You joined via invite link".to_string();
                        updated_row = Some((message.id.clone(), message.body.clone()));
                        handled_in_memory = true;
                        break;
                    }
                    if message.body == "You were removed from the group"
                        || message.body == "You joined via invite link"
                    {
                        handled_in_memory = true;
                        break;
                    }
                }
            }
            if let Some((message_id, body)) = updated_row {
                let _ = self
                    .app_store
                    .update_system_notice_body(chat_id, &message_id, &body);
            } else if !handled_in_memory {
                let _ = self
                    .app_store
                    .rewrite_latest_local_group_join_notice(chat_id);
            }
            return;
        }
        let tracked = self
            .group_member_add_notice_ids
            .get(&(group_id.clone(), member_hex.clone()))
            .cloned();
        let member_left_notice =
            format!("{} left the group", self.owner_display_label(&member_hex));
        if let Some((prev_rev, added_rev, message_id)) = tracked {
            if prev_rev < notice.revision && notice.revision <= added_rev {
                let mut updated_row: Option<String> = None;
                let mut found_in_memory = false;
                if let Some(thread) = self.threads.get_mut(chat_id) {
                    if let Some(message) = thread
                        .messages
                        .iter_mut()
                        .rev()
                        .find(|message| message.id == message_id)
                    {
                        found_in_memory = true;
                        if let Some(prefix) = message.body.strip_suffix(GROUP_MEMBER_ADDED_SUFFIX) {
                            message.body =
                                format!("{prefix}{GROUP_MEMBER_JOINED_VIA_INVITE_SUFFIX}");
                            updated_row = Some(message.body.clone());
                        }
                    }
                }
                if let Some(body) = updated_row {
                    let _ = self
                        .app_store
                        .update_system_notice_body(chat_id, &message_id, &body);
                } else if !found_in_memory {
                    if let Ok(stored) = self.app_store.load_messages_around(chat_id, &message_id, 0, 0)
                    {
                        if let Some(message) = stored.first() {
                            if let Some(prefix) =
                                message.body.strip_suffix(GROUP_MEMBER_ADDED_SUFFIX)
                            {
                                let body =
                                    format!("{prefix}{GROUP_MEMBER_JOINED_VIA_INVITE_SUFFIX}");
                                let _ = self.app_store.update_system_notice_body(
                                    chat_id,
                                    &message_id,
                                    &body,
                                );
                            }
                        }
                    }
                }
            }
            return;
        }
        let mut handled_in_memory = false;
        let mut updated_row: Option<(String, String)> = None;
        if let Some(thread) = self.threads.get_mut(chat_id) {
            for message in thread.messages.iter_mut().rev() {
                if message.kind != ChatMessageKind::System || message.author != "Iris" {
                    continue;
                }
                if message.system_notice_owner_pubkey_hex.as_deref() == Some(member_hex.as_str()) {
                    if let Some(prefix) = message.body.strip_suffix(GROUP_MEMBER_ADDED_SUFFIX) {
                        message.body =
                            format!("{prefix}{GROUP_MEMBER_JOINED_VIA_INVITE_SUFFIX}");
                        updated_row = Some((message.id.clone(), message.body.clone()));
                    }
                    handled_in_memory = true;
                    break;
                }
                if message.body == member_left_notice
                    || message.body == "You were removed from the group"
                {
                    handled_in_memory = true;
                    break;
                }
            }
        }
        if let Some((message_id, body)) = updated_row {
            let _ = self
                .app_store
                .update_system_notice_body(chat_id, &message_id, &body);
        } else if !handled_in_memory {
            let _ = self
                .app_store
                .rewrite_latest_member_add_notice_to_invite_join(
                    chat_id,
                    &member_hex,
                    &member_left_notice,
                    GROUP_MEMBER_ADDED_SUFFIX,
                    GROUP_MEMBER_JOINED_VIA_INVITE_SUFFIX,
                );
        }
    }

    fn buffer_pending_group_invite_join_notice(
        &mut self,
        group_id: &str,
        member_hex: &str,
        revision: u64,
        sender_hex: &str,
    ) {
        let key = (
            group_id.to_string(),
            format!("{PENDING_INVITE_JOIN_PREFIX}{member_hex}:{revision}"),
        );
        if !self.group_member_add_notice_ids.contains_key(&key) {
            let pending_count = self
                .group_member_add_notice_ids
                .keys()
                .filter(|(_, member_key)| member_key.starts_with(PENDING_INVITE_JOIN_PREFIX))
                .count();
            if pending_count >= MAX_PENDING_INVITE_JOIN_NOTICES {
                return;
            }
        }
        self.group_member_add_notice_ids
            .insert(key, (revision, 0, sender_hex.to_string()));
    }

    pub(super) fn replay_pending_group_invite_join_notices(
        &mut self,
        group_id: &str,
        current_revision: u64,
    ) {
        let ready_keys: Vec<(String, String)> = self
            .group_member_add_notice_ids
            .iter()
            .filter_map(|((k_group, k_member), (rev, _, _))| {
                (k_group == group_id
                    && k_member.starts_with(PENDING_INVITE_JOIN_PREFIX)
                    && *rev <= current_revision)
                    .then(|| (k_group.clone(), k_member.clone()))
            })
            .collect();
        if ready_keys.is_empty() {
            return;
        }
        let mut ready = Vec::with_capacity(ready_keys.len());
        for key in ready_keys {
            if let Some((revision, _, sender_hex)) = self.group_member_add_notice_ids.remove(&key) {
                if let Some(member_hex) = key
                    .1
                    .strip_prefix(PENDING_INVITE_JOIN_PREFIX)
                    .and_then(|rest| rest.rsplit_once(':'))
                    .map(|(member, _)| member.to_string())
                {
                    ready.push((revision, member_hex, sender_hex));
                }
            }
        }
        ready.sort();
        let chat_id = group_chat_id(group_id);
        for (revision, member_hex, sender_hex) in ready {
            if self.is_owner_blocked(&sender_hex) {
                continue;
            }
            let Ok(sender_pk) = PublicKey::from_hex(&sender_hex) else {
                continue;
            };
            let content = serde_json::json!({
                "v": 1,
                "member": member_hex,
                "revision": revision,
            })
            .to_string();
            self.apply_group_invite_join_notice_inner(&chat_id, sender_pk, &content, false);
        }
    }

    pub(super) fn apply_group_metadata_notice(
        &mut self,
        previous: Option<&GroupSnapshot>,
        group: &GroupSnapshot,
    ) {
        self.apply_group_metadata_notice_with_add_source(
            previous,
            group,
            GroupMemberAddSource::DirectAdd,
        );
    }

    pub(super) fn apply_group_metadata_notice_with_add_source(
        &mut self,
        previous: Option<&GroupSnapshot>,
        group: &GroupSnapshot,
        add_source: GroupMemberAddSource,
    ) {
        let chat_id = group_chat_id(&group.group_id);
        let now = unix_now().get();
        match previous {
            None if self.is_removed_from_group(&chat_id) => {
                self.push_system_notice(&chat_id, "You were removed from the group".into(), now)
            }
            None => {
                let joined_via_invite = self.logged_in.as_ref().is_some_and(|local| {
                    local.owner_pubkey.to_bytes() != group.created_by.to_bytes()
                }) && self.take_pending_group_invite(&group.group_id);
                let notice = if joined_via_invite {
                    "You joined via invite link".to_string()
                } else {
                    format!("Group created: {}", group.name)
                };
                self.push_system_notice(&chat_id, notice, now)
            }
            Some(previous) => {
                if previous.name != group.name {
                    self.push_system_notice(
                        &chat_id,
                        format!("Group renamed to {}", group.name),
                        now,
                    );
                }
                let added_members = group
                    .members
                    .iter()
                    .filter(|owner| !previous.members.iter().any(|existing| existing == *owner))
                    .collect::<Vec<_>>();
                let added_names = added_members
                    .iter()
                    .map(|owner| self.owner_display_label(&owner.to_string()))
                    .collect::<Vec<_>>();
                let added_label = match added_names.as_slice() {
                    [] => None,
                    [name] => Some(name.clone()),
                    [first, second] => Some(format!("{first} and {second}")),
                    [first, second, third] => Some(format!("{first}, {second} and {third}")),
                    [first, second, others @ ..] => {
                        Some(format!("{first}, {second} and {} others", others.len()))
                    }
                };
                if let Some(added_label) = added_label {
                    let body = if add_source == GroupMemberAddSource::InviteLink
                        && added_members.len() == 1
                    {
                        format!("{added_label}{GROUP_MEMBER_JOINED_VIA_INVITE_SUFFIX}")
                    } else {
                        let verb = if added_members.len() == 1 {
                            "was"
                        } else {
                            "were"
                        };
                        format!("{added_label} {verb} added to the group")
                    };
                    let single_added = match added_members.as_slice() {
                        [owner] => Some(owner.to_string()),
                        _ => None,
                    };
                    let inserted_id = self.push_system_notice_with_profile(
                        &chat_id,
                        body,
                        now,
                        single_added.clone(),
                    );
                    if let (GroupMemberAddSource::DirectAdd, Some(owner_hex), Some(message_id)) =
                        (add_source, single_added, inserted_id)
                    {
                        self.group_member_add_notice_ids.insert(
                            (group.group_id.clone(), owner_hex),
                            (previous.revision, group.revision, message_id),
                        );
                    } else {
                        for owner in &added_members {
                            self.group_member_add_notice_ids
                                .remove(&(group.group_id.clone(), owner.to_string()));
                        }
                    }
                }
                for owner in previous
                    .members
                    .iter()
                    .filter(|owner| !group.members.iter().any(|existing| existing == *owner))
                {
                    let owner_hex = owner.to_string();
                    self.group_member_add_notice_ids
                        .remove(&(group.group_id.clone(), owner_hex.clone()));
                    let notice = if self
                        .logged_in
                        .as_ref()
                        .is_some_and(|local| local.owner_pubkey.to_bytes() == owner.to_bytes())
                    {
                        "You were removed from the group".to_string()
                    } else {
                        format!(
                            "{} left the group",
                            self.owner_display_label(&owner_hex)
                        )
                    };
                    self.push_system_notice_with_profile(&chat_id, notice, now, Some(owner_hex));
                }
                if previous.admins != group.admins {
                    self.push_system_notice(
                        &chat_id,
                        self.admin_change_notice(previous, group),
                        now,
                    );
                }
            }
        }
    }

    pub(super) fn sync_runtime_groups(&mut self) {}

    fn admin_change_notice(&self, previous: &GroupSnapshot, group: &GroupSnapshot) -> String {
        let added = group
            .admins
            .iter()
            .find(|admin| !previous.admins.iter().any(|existing| existing == *admin));
        if let Some(owner) = added {
            return format!(
                "{} became an admin",
                self.owner_display_label(&owner.to_string())
            );
        }
        let removed = previous
            .admins
            .iter()
            .find(|admin| !group.admins.iter().any(|existing| existing == *admin));
        if let Some(owner) = removed {
            return format!(
                "{} is no longer an admin",
                self.owner_display_label(&owner.to_string())
            );
        }
        "Group admins changed".to_string()
    }
}
