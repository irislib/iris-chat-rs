use super::chat_typing::typing_indicator_is_active;
use super::*;
use crate::state::{ChatKind, ChatMessageKind, MutualGroupsSnapshot};
use std::collections::HashMap;

mod blocked_people;
mod devices;
mod mention_notifications;

/// Direct chats where every loaded message is incoming behave like a
/// Signal "message request": somebody messaged us, we haven't replied,
/// so the UI gates the conversation behind Accept / Delete / Block and
/// suppresses outgoing receipts. The thread flips out of request state
/// when the peer is in the accepted-peers set (Signal's whitelist),
/// which happens on explicit Accept or on sending the first outgoing
/// message.
pub(super) fn is_message_request_thread(
    thread: &ThreadRecord,
    kind: &ChatKind,
    accepted_owner_pubkeys: &[String],
    group_creator_hex: Option<&str>,
    local_owner_hex: Option<&str>,
    request_decision: Option<&str>,
) -> bool {
    // A durable decision already incorporates authenticated engagement by time.
    // Old loaded messages must not bypass a later rejection or reset.
    if let Some(decision) = request_decision {
        return decision != "accepted";
    }
    if accepted_owner_pubkeys.contains(&thread.chat_id) {
        return false;
    }
    // Any outgoing message — including ones self-synced from a linked
    // device after we replied there — counts as implicit acceptance,
    // so the bar disappears on every device once the user engages
    // anywhere.
    if thread.messages.iter().any(|m| m.is_outgoing) {
        return false;
    }
    match kind {
        ChatKind::Direct => thread
            .messages
            .iter()
            .any(|m| !m.is_outgoing && matches!(m.kind, ChatMessageKind::User)),
        ChatKind::Group => {
            // Group adds by unknowns get the same Signal-style request
            // gate: we created it, the creator is in our accepted set
            // (Signal whitelist equivalent), or it's a request.
            let Some(creator) = group_creator_hex else {
                return false;
            };
            if local_owner_hex == Some(creator) {
                return false;
            }
            if accepted_owner_pubkeys.iter().any(|hex| hex == creator) {
                return false;
            }
            true
        }
    }
}

impl AppCore {
    /// Reads the thread record + chat kind for `chat_id` and answers
    /// the same question as the `is_request` snapshot field. Used by
    /// the receipt pipeline to suppress "delivered" emission for
    /// requests that the user hasn't accepted yet.
    pub(super) fn thread_is_message_request(&self, chat_id: &str) -> bool {
        let Some(thread) = self.threads.get(chat_id) else {
            return false;
        };
        let kind = chat_kind_for_id(chat_id);
        let group_creator_hex = parse_group_id_from_chat_id(chat_id)
            .and_then(|group_id| self.groups.get(&group_id))
            .map(|group| group.created_by.to_string());
        let local_owner_hex = self
            .logged_in
            .as_ref()
            .map(|logged_in| logged_in.owner_pubkey.to_hex());
        is_message_request_thread(
            thread,
            &kind,
            &self.preferences.accepted_owner_pubkeys,
            group_creator_hex.as_deref(),
            local_owner_hex.as_deref(),
            self.request_decision(chat_id)
                .map(|state| state.decision)
                .as_deref(),
        )
    }

    pub(super) fn is_owner_blocked(&self, owner_pubkey_hex: &str) -> bool {
        let needle = owner_pubkey_hex.trim().to_lowercase();
        if needle.is_empty() {
            return false;
        }
        self.preferences
            .blocked_owner_pubkeys
            .iter()
            .any(|hex| hex == &needle)
    }

    fn chat_participants_for_thread(
        &self,
        chat_id: &str,
        group_snapshot: Option<&GroupSnapshot>,
        local_owner_hex: Option<&str>,
        social_ctx: &social_connection::SocialConnectionContext<'_>,
    ) -> Vec<ChatParticipantSnapshot> {
        let mut owners = if let Some(group) = group_snapshot {
            group
                .members
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
        } else {
            vec![chat_id.to_string()]
        };
        if let Some(local_owner_hex) = local_owner_hex.filter(|_| group_snapshot.is_none()) {
            owners.push(local_owner_hex.to_string());
        }
        owners.sort();
        owners.dedup();
        owners
            .into_iter()
            .map(|owner| self.participant_snapshot_for_owner(&owner, local_owner_hex, social_ctx))
            .collect()
    }

    fn participant_snapshot_for_owner(
        &self,
        owner_hex: &str,
        local_owner_hex: Option<&str>,
        social_ctx: &social_connection::SocialConnectionContext<'_>,
    ) -> ChatParticipantSnapshot {
        let is_local_owner = local_owner_hex == Some(owner_hex);
        let display_name = if is_local_owner {
            self.state
                .account
                .as_ref()
                .map(|account| account.display_name.trim().to_string())
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| self.owner_display_label(owner_hex))
        } else {
            self.owner_display_label(owner_hex)
        };
        ChatParticipantSnapshot {
            social_connection: self.social_connection_with_context(social_ctx, owner_hex),
            owner_pubkey_hex: owner_hex.to_string(),
            display_name,
            picture_url: self.owner_picture_url(owner_hex),
            is_local_owner,
        }
    }

    fn cached_owner_label_and_picture(
        &self,
        author_cache: &mut HashMap<String, (String, Option<String>)>,
        owner_hex: &str,
    ) -> (String, Option<String>) {
        if let Some(cached) = author_cache.get(owner_hex) {
            return cached.clone();
        }
        let entry = (
            self.owner_display_label(owner_hex),
            self.owner_picture_url(owner_hex),
        );
        author_cache.insert(owner_hex.to_string(), entry.clone());
        entry
    }

    fn last_message_preview_author(
        &self,
        thread_kind: &ChatKind,
        last_message: Option<&ChatMessageSnapshot>,
        preview: Option<&str>,
        local_owner_hex: Option<&str>,
    ) -> Option<String> {
        if *thread_kind != ChatKind::Group {
            return None;
        }
        let message = last_message?;
        if !matches!(message.kind, ChatMessageKind::User) {
            return None;
        }
        if preview.is_none_or(|text| text.trim().is_empty()) {
            return None;
        }
        if message.is_outgoing
            || (local_owner_hex.is_some()
                && message.author_owner_pubkey_hex.as_deref() == local_owner_hex)
        {
            return Some("You".to_string());
        }
        if let Some(owner_hex) = message.author_owner_pubkey_hex.as_deref() {
            let label = self.owner_display_label(owner_hex);
            let trimmed = label.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
        let fallback = message.author.trim();
        (!fallback.is_empty()).then(|| fallback.to_string())
    }

    fn decorate_message_snapshot(
        &self,
        message: &ChatMessageSnapshot,
        chat_id: &str,
        local_owner_hex: Option<&str>,
        author_cache: &mut HashMap<String, (String, Option<String>)>,
    ) -> ChatMessageSnapshot {
        let mut decorated = message.clone();
        for attachment in &mut decorated.attachments {
            attachment.uploaded_urls = self
                .attachment_service
                .as_ref()
                .map(|service| service.store.uploaded_urls(&attachment.nhash))
                .unwrap_or_default();
        }
        let author_owner = decorated.author_owner_pubkey_hex.clone().or_else(|| {
            if matches!(decorated.kind, ChatMessageKind::System) {
                None
            } else if decorated.is_outgoing {
                local_owner_hex.map(ToString::to_string)
            } else if !is_group_chat_id(chat_id) {
                Some(chat_id.to_string())
            } else {
                None
            }
        });
        if let Some(owner) = author_owner {
            let (label, picture) = self.cached_owner_label_and_picture(author_cache, &owner);
            decorated.author = label;
            decorated.author_picture_url = picture;
            decorated.author_owner_pubkey_hex = Some(owner);
        }
        for delivery in &mut decorated.recipient_deliveries {
            let (label, picture) =
                self.cached_owner_label_and_picture(author_cache, &delivery.owner_pubkey_hex);
            delivery.display_name = label;
            delivery.picture_url = picture;
        }
        for reactor in &mut decorated.reactors {
            let (label, picture) =
                self.cached_owner_label_and_picture(author_cache, &reactor.author);
            reactor.display_name = label;
            reactor.picture_url = picture;
        }
        direct_files::decorate(
            &mut decorated,
            self.state.account.as_ref(),
            &self.app_store.shared(),
        );
        decorated
    }
}

struct ThreadPresentation {
    display_name: String,
    nickname: Option<String>,
    contact_note: Option<String>,
    profile_name: Option<String>,
    subtitle: Option<String>,
    picture_url: Option<String>,
    about: Option<String>,
    member_count: u64,
}

impl AppCore {
    fn thread_presentation(
        &self,
        chat_id: &str,
        group: Option<&GroupSnapshot>,
        include_group_member_subtitle: bool,
    ) -> ThreadPresentation {
        let contact_note = self
            .owner_profiles
            .get(chat_id)
            .and_then(|profile| profile.contact_note.clone());
        if let Some(group) = group {
            return ThreadPresentation {
                display_name: group.name.clone(),
                nickname: None,
                contact_note,
                profile_name: None,
                subtitle: include_group_member_subtitle
                    .then(|| format!("{} members", group.members.len())),
                picture_url: self.group_picture_url(group),
                about: group.about.clone(),
                member_count: group.members.len() as u64,
            };
        }
        let nickname = self.owner_nickname(chat_id);
        let profile_name = self.owner_profile_name(chat_id);
        let subtitle = match (nickname.as_deref(), profile_name.as_deref()) {
            (Some(nick), Some(profile)) if profile != nick => Some(profile.to_string()),
            _ => None,
        };
        ThreadPresentation {
            display_name: self.direct_chat_display_label(chat_id),
            nickname,
            contact_note,
            profile_name,
            subtitle,
            picture_url: self.owner_picture_url(chat_id),
            about: self.owner_about(chat_id),
            member_count: 0,
        }
    }
}

mod network_state;

/// Compare visible state, keeping diagnostic-only churn local while hidden.
fn state_content_eq(a: &AppState, b: &AppState, include_diagnostics: bool) -> bool {
    a.call == b.call
        && a.router == b.router
        && a.account == b.account
        && a.device_roster == b.device_roster
        && a.device_history_sync == b.device_history_sync
        && a.busy == b.busy
        && a.chat_list == b.chat_list
        && a.current_chat == b.current_chat
        && a.group_details == b.group_details
        && a.public_invite == b.public_invite
        && a.link_device == b.link_device
        && network_state::content_eq(
            a.network_status.as_ref(),
            b.network_status.as_ref(),
            include_diagnostics,
        )
        && a.mobile_push == b.mobile_push
        && a.preferences == b.preferences
        && a.user_discovery_revision == b.user_discovery_revision
        && a.user_discovery_syncing == b.user_discovery_syncing
        && a.toast == b.toast
}

impl AppCore {
    /// A send action needs its pending row visible while its protocol work is
    /// still running, including inside the FFI pump's coalesced batch. Keep
    /// storage, protocol checkpoints and other updates under the normal batch
    /// guard; only publish this immediate user feedback.
    pub(super) fn emit_pending_message_state(&mut self) {
        self.rebuild_state_inner();
        self.emit_state_inner();
    }

    pub(super) fn rebuild_state(&mut self) {
        if self.batch.depth > 0 {
            self.batch.dirty_state = true;
            return;
        }
        self.rebuild_state_inner();
    }

    fn rebuild_state_inner(&mut self) {
        if self.logged_in.is_some() && !self.state.busy.restoring_session {
            let _ = self.ensure_attachment_service();
        }
        let t0 = crate::perflog::now_ms();
        self.state.account = self.build_account_snapshot();
        self.state.device_roster = self.build_device_roster_snapshot();
        self.refresh_relay_connection_status_from_cached_statuses();
        self.state.network_status = Some(self.build_network_status_snapshot());
        self.state.public_invite = self.build_public_invite_snapshot();
        self.state.link_device = self.build_link_device_snapshot();
        // Mobile push snapshot drives the FCM/APNs push subscription
        // author list. Recompute every rebuild so newly tracked DM
        // peers / group senders (which the tracker exposes lazily via
        // `known_message_author_hexes`) are reflected immediately on
        // mobile. The historical heavy `sessions` vec is gone, so
        // building this is just a HashSet walk + sort.
        let next_mobile_push = self.build_mobile_push_sync_snapshot();
        if next_mobile_push != self.cached_mobile_push {
            self.cached_mobile_push = next_mobile_push;
        }
        self.mobile_push_dirty = false;
        self.state.mobile_push = self.cached_mobile_push.clone();
        self.state.preferences = self.preferences.clone();
        self.state.blocked_people = self.blocked_people_snapshot();
        self.state.message_visibility_revision = self.message_visibility_revision();
        self.state.user_discovery_revision = self.user_discovery_revision;
        self.state.user_discovery_syncing = self.user_discovery_syncing;

        let default_screen = match self
            .logged_in
            .as_ref()
            .map(|logged_in| logged_in.authorization_state)
        {
            None => Screen::Welcome,
            Some(
                LocalAuthorizationState::Authorized | LocalAuthorizationState::AwaitingApproval,
            ) => Screen::ChatList,
            Some(LocalAuthorizationState::Revoked) => Screen::DeviceRevoked,
        };

        self.prune_expired_typing_indicators();
        let now = unix_now().get();
        let pinned_ids: HashSet<String> = self
            .preferences
            .pinned_chat_ids
            .iter()
            .filter_map(|id| self.normalize_local_chat_setting_id(id))
            .collect();
        let mut muted_ids: HashSet<String> = self
            .preferences
            .muted_chat_ids
            .iter()
            .filter_map(|id| self.normalize_local_chat_setting_id(id))
            .collect();
        for mute in &self.preferences.timed_chat_mutes {
            if mute.until_secs > now {
                if let Some(id) = self.normalize_local_chat_setting_id(&mute.chat_id) {
                    muted_ids.insert(id);
                }
            }
        }
        let social_ctx = self.social_connection_context();

        // Blocking keeps pre-block history readable; sending and post-block messages stay gated.
        let mut threads: Vec<&ThreadRecord> = self.threads.values().collect();
        threads.sort_by(|left, right| {
            let left_pinned = !pinned_ids.is_empty() && pinned_ids.contains(&left.chat_id);
            let right_pinned = !pinned_ids.is_empty() && pinned_ids.contains(&right.chat_id);
            right_pinned.cmp(&left_pinned).then_with(|| {
                self.thread_visible_updated_at_secs(right)
                    .cmp(&self.thread_visible_updated_at_secs(left))
            })
        });

        let local_owner_hex = self
            .logged_in
            .as_ref()
            .map(|logged_in| logged_in.owner_pubkey.to_hex());
        let chat_list = threads
            .iter()
            .map(|thread| {
                let last_message = thread.messages.iter().rev().find(|m| {
                    !self.is_live_call_history(m) && !self.message_is_hidden(&thread.chat_id, m)
                });
                let thread_kind = chat_kind_for_id(&thread.chat_id);
                let group = self.group_for_chat_id(&thread.chat_id);
                let is_muted = !muted_ids.is_empty() && muted_ids.contains(&thread.chat_id);
                let is_pinned = !pinned_ids.is_empty() && pinned_ids.contains(&thread.chat_id);
                let presentation = self.thread_presentation(&thread.chat_id, group, false);
                let is_request = self.thread_is_message_request(&thread.chat_id);
                let last_message_preview = last_message.map(message_preview);
                let last_message_author = self.last_message_preview_author(
                    &thread_kind,
                    last_message,
                    last_message_preview.as_deref(),
                    local_owner_hex.as_deref(),
                );
                ChatThreadSnapshot {
                    new_chat_notification_id: self
                        .new_chat_notifications
                        .get(&thread.chat_id)
                        .cloned(),
                    social_connection: self
                        .social_connection_with_context(&social_ctx, &thread.chat_id),
                    chat_id: thread.chat_id.clone(),
                    kind: thread_kind,
                    display_name: presentation.display_name,
                    nickname: presentation.nickname,
                    contact_note: presentation.contact_note,
                    profile_name: presentation.profile_name,
                    subtitle: presentation.subtitle,
                    picture_url: presentation.picture_url,
                    about: presentation.about,
                    member_count: presentation.member_count,
                    last_message_preview,
                    last_message_author,
                    last_message_at_secs: last_message.map(|message| message.created_at_secs),
                    last_message_is_outgoing: last_message.map(|message| message.is_outgoing),
                    last_message_id: last_message.map(|message| message.id.clone()),
                    unread_mention_messages: self.unread_mention_messages(thread),
                    last_message_delivery: last_message
                        .filter(|message| message.call.is_none())
                        .map(|message| message.delivery.clone()),
                    unread_count: self.thread_visible_unread_count(thread),
                    is_typing: self.thread_has_typing_indicator(&thread.chat_id),
                    is_muted,
                    is_pinned,
                    draft: thread.draft.clone(),
                    is_request,
                }
            })
            .collect();

        // A profile or group details screen can be opened over another
        // conversation. Keep that chat active for Back, while projecting the
        // viewed conversation's own snapshot (including TTL) while visible.
        let current_chat_id = match self.screen_stack.last() {
            Some(Screen::DirectChatInfo { chat_id }) => Some(chat_id.clone()),
            Some(Screen::GroupDetails { group_id }) => Some(group_chat_id(group_id)),
            _ => self.active_chat_id.clone(),
        };

        let current_chat = current_chat_id
            .as_deref()
            .and_then(|chat_id| self.threads.get(chat_id))
            .map(|thread| {
                let group = self.group_for_chat_id(&thread.chat_id);
                let is_muted = !muted_ids.is_empty() && muted_ids.contains(&thread.chat_id);
                let presentation = self.thread_presentation(&thread.chat_id, group, true);
                let current_chat_kind = chat_kind_for_id(&thread.chat_id);
                let is_request = self.thread_is_message_request(&thread.chat_id);
                let mut author_cache = HashMap::new();
                CurrentChatSnapshot {
                    contact_identity: self.contact_identity(&thread.chat_id),
                    social_connection: self
                        .social_connection_with_context(&social_ctx, &thread.chat_id),
                    chat_id: thread.chat_id.clone(),
                    kind: current_chat_kind.clone(),
                    display_name: presentation.display_name,
                    nickname: presentation.nickname,
                    contact_note: presentation.contact_note,
                    profile_name: presentation.profile_name,
                    subtitle: presentation.subtitle,
                    picture_url: presentation.picture_url,
                    about: presentation.about,
                    group_id: group.map(|group| group.group_id.clone()),
                    member_count: presentation.member_count,
                    message_ttl_seconds: self
                        .chat_message_ttl_seconds
                        .get(&thread.chat_id)
                        .copied(),
                    is_muted,
                    participants: self.chat_participants_for_thread(
                        &thread.chat_id,
                        group,
                        local_owner_hex.as_deref(),
                        &social_ctx,
                    ),
                    messages: thread
                        .messages
                        .iter()
                        .filter(|message| {
                            !self.is_live_call_history(message)
                                && !self.message_is_hidden(&thread.chat_id, message)
                        })
                        .map(|message| {
                            self.decorate_message_snapshot(
                                message,
                                &thread.chat_id,
                                local_owner_hex.as_deref(),
                                &mut author_cache,
                            )
                        })
                        .collect(),
                    typing_indicators: self.typing_indicator_snapshots(&thread.chat_id),
                    draft: thread.draft.clone(),
                    is_request,
                    direct_chat_capability: self
                        .chat_capability(&thread.chat_id, &current_chat_kind),
                }
            });
        drop(social_ctx);
        self.state.chat_list = chat_list;
        self.state.current_chat = current_chat;

        self.state.group_details = self.screen_stack.last().and_then(|screen| match screen {
            Screen::GroupDetails { group_id } => self.build_group_details_snapshot(group_id),
            _ => None,
        });

        self.state.router = Router {
            default_screen,
            screen_stack: self.screen_stack.clone(),
        };
        crate::perflog!(
            "rebuild_state ms={} threads={} cur_msgs={}",
            crate::perflog::now_ms().saturating_sub(t0),
            self.threads.len(),
            self.state
                .current_chat
                .as_ref()
                .map(|c| c.messages.len())
                .unwrap_or(0)
        );
    }

    pub(super) fn prune_expired_typing_indicators(&mut self) {
        if self.typing_indicators.is_empty() {
            return;
        }
        let now = unix_now().get();
        let latest_message_secs_by_chat = self.latest_message_secs_by_chat();
        self.typing_indicators.retain(|_, indicator| {
            typing_indicator_is_active(indicator, now, &latest_message_secs_by_chat)
        });
    }

    pub(super) fn thread_has_typing_indicator(&self, chat_id: &str) -> bool {
        if self.typing_indicators.is_empty() {
            return false;
        }
        let now = unix_now().get();
        let latest_message_secs = self.latest_message_secs_for_chat(chat_id);
        self.typing_indicators.values().any(|indicator| {
            indicator.chat_id == chat_id
                && !self.is_owner_blocked(&indicator.author_owner_hex)
                && indicator.expires_at_secs > now
                && indicator.last_event_secs > latest_message_secs
        })
    }

    pub(super) fn typing_indicator_snapshots(&self, chat_id: &str) -> Vec<TypingIndicatorSnapshot> {
        if self.typing_indicators.is_empty() {
            return Vec::new();
        }
        let now = unix_now().get();
        let latest_message_secs = self.latest_message_secs_for_chat(chat_id);
        let mut indicators = self
            .typing_indicators
            .values()
            .filter(|indicator| {
                indicator.chat_id == chat_id
                    && !self.is_owner_blocked(&indicator.author_owner_hex)
                    && indicator.expires_at_secs > now
                    && indicator.last_event_secs > latest_message_secs
            })
            .map(|indicator| TypingIndicatorSnapshot {
                chat_id: indicator.chat_id.clone(),
                display_name: self.owner_display_label(&indicator.author_owner_hex),
                expires_at_secs: indicator.expires_at_secs,
            })
            .collect::<Vec<_>>();
        indicators.sort_by(|left, right| left.display_name.cmp(&right.display_name));
        indicators
    }

    fn latest_message_secs_for_chat(&self, chat_id: &str) -> u64 {
        self.threads
            .get(chat_id)
            .and_then(|thread| thread.messages.last())
            .map(|message| message.created_at_secs)
            .unwrap_or(0)
    }

    fn latest_message_secs_by_chat(&self) -> BTreeMap<String, u64> {
        self.threads
            .iter()
            .filter_map(|(chat_id, thread)| {
                thread
                    .messages
                    .last()
                    .map(|message| (chat_id.clone(), message.created_at_secs))
            })
            .collect()
    }

    pub(super) fn build_account_snapshot(&self) -> Option<AccountSnapshot> {
        let logged_in = self.logged_in.as_ref()?;
        let owner_public_key_hex = logged_in.owner_pubkey.to_hex();
        let owner_npub = owner_npub_from_owner(logged_in.owner_pubkey)
            .unwrap_or_else(|| owner_public_key_hex.clone());
        let display_name = self.owner_display_label(&owner_public_key_hex);
        let picture_url = self.owner_picture_url(&owner_public_key_hex);
        let about = self.owner_about(&owner_public_key_hex);
        let device_public_key_hex = logged_in.device_keys.public_key().to_hex();
        let device_npub = logged_in
            .device_keys
            .public_key()
            .to_bech32()
            .unwrap_or_else(|_| device_public_key_hex.clone());

        Some(AccountSnapshot {
            public_key_hex: owner_public_key_hex,
            npub: owner_npub,
            display_name,
            picture_url,
            about,
            device_public_key_hex,
            device_npub,
            has_owner_signing_authority: logged_in.owner_keys.is_some(),
            authorization_state: public_authorization_state(logged_in.authorization_state),
        })
    }

    pub(super) fn build_network_status_snapshot(&self) -> NetworkStatusSnapshot {
        let recent_event_count = self.debug_event_counters.app_keys_events
            + self.debug_event_counters.invite_events
            + self.debug_event_counters.invite_response_events
            + self.debug_event_counters.message_events
            + self.debug_event_counters.group_events
            + self.debug_event_counters.other_events;
        let last_debug = self.debug_log.back();

        NetworkStatusSnapshot {
            relay_set_id: RELAY_SET_ID.to_string(),
            relay_urls: self.preferences.nostr_relay_urls.clone(),
            relay_connections: self.build_relay_connection_snapshots(),
            connected_relay_count: self.relay_connected_count,
            all_relays_offline_since_secs: self.all_relays_offline_since_secs,
            syncing: self.state.busy.syncing_network,
            pending_outbound_count: self.pending_relay_publishes.len() as u64,
            pending_group_control_count: 0,
            recent_event_count,
            recent_log_count: self.debug_log.len() as u64,
            last_debug_category: last_debug.map(|entry| entry.category.clone()),
            last_debug_detail: last_debug.map(|entry| entry.detail.clone()),
        }
    }

    fn build_relay_connection_snapshots(&self) -> Vec<RelayConnectionSnapshot> {
        let by_url = &self.relay_status.by_url;
        let relay_statuses = by_url
            .iter()
            .map(|(url, status)| (url.clone(), relay_connection_status(*status).to_string()))
            .collect::<BTreeMap<_, _>>();

        self.preferences
            .nostr_relay_urls
            .iter()
            .map(|url| RelayConnectionSnapshot {
                url: url.clone(),
                status: relay_statuses
                    .get(url)
                    .cloned()
                    .unwrap_or_else(|| "connecting".to_string()),
            })
            .collect()
    }

    pub(super) fn build_link_device_snapshot(&self) -> Option<LinkDeviceSnapshot> {
        if let Some(pending) = self.pending_linked_device.as_ref() {
            return Some(LinkDeviceSnapshot {
                url: pending.pairing_url.clone(),
                device_input: pending.device_keys.public_key().to_bech32().ok()?,
            });
        }

        let logged_in = self.logged_in.as_ref()?;
        if logged_in.owner_keys.is_some()
            || logged_in.authorization_state != LocalAuthorizationState::AwaitingApproval
        {
            return None;
        }

        let mut invite = self.protocol_engine.as_ref()?.local_invite()?;
        invite.purpose = Some("link".to_string());
        invite.owner_public_key = Some(logged_in.owner_pubkey);
        Some(LinkDeviceSnapshot {
            url: super::invites::chat_invite_url(&invite).ok()?,
            device_input: logged_in.device_keys.public_key().to_bech32().ok()?,
        })
    }

    pub(super) fn group_for_chat_id(&self, chat_id: &str) -> Option<&GroupSnapshot> {
        let group_id = parse_group_id_from_chat_id(chat_id)?;
        self.groups.get(&group_id)
    }

    pub(super) fn mutual_groups_snapshot(&self, owner_input: &str) -> MutualGroupsSnapshot {
        let Ok((owner_hex, _)) = parse_peer_input(owner_input) else {
            return MutualGroupsSnapshot::default();
        };
        let Some(local_owner_hex) = self
            .logged_in
            .as_ref()
            .map(|logged_in| logged_in.owner_pubkey.to_hex())
        else {
            return MutualGroupsSnapshot::default();
        };

        let mut groups = self
            .groups
            .values()
            .filter_map(|group| {
                let has_peer = group
                    .members
                    .iter()
                    .any(|member| member.to_string() == owner_hex);
                let has_local_owner = group
                    .members
                    .iter()
                    .any(|member| member.to_string() == local_owner_hex);
                if !has_peer || !has_local_owner {
                    return None;
                }

                let chat_id = group_chat_id(&group.group_id);
                let thread = self.threads.get(&chat_id)?;
                let last_message = thread.messages.iter().rev().find(|m| {
                    !self.is_live_call_history(m) && !self.message_is_hidden(&thread.chat_id, m)
                });
                let last_message_preview = last_message.map(message_preview);
                let last_message_author = self.last_message_preview_author(
                    &ChatKind::Group,
                    last_message,
                    last_message_preview.as_deref(),
                    Some(local_owner_hex.as_str()),
                );
                Some(ChatThreadSnapshot {
                    new_chat_notification_id: None,
                    social_connection: None,
                    chat_id,
                    kind: ChatKind::Group,
                    display_name: group.name.clone(),
                    nickname: None,
                    contact_note: None,
                    profile_name: None,
                    subtitle: None,
                    picture_url: None,
                    about: None,
                    member_count: group.members.len() as u64,
                    last_message_preview,
                    last_message_author,
                    last_message_at_secs: last_message.map(|message| message.created_at_secs),
                    last_message_is_outgoing: last_message.map(|message| message.is_outgoing),
                    last_message_id: last_message.map(|message| message.id.clone()),
                    unread_mention_messages: self.unread_mention_messages(thread),
                    last_message_delivery: last_message
                        .filter(|message| message.call.is_none())
                        .map(|message| message.delivery.clone()),
                    unread_count: self.thread_visible_unread_count(thread),
                    is_typing: false,
                    is_muted: self.is_chat_muted(&thread.chat_id),
                    is_pinned: self.is_chat_pinned(&thread.chat_id),
                    draft: thread.draft.clone(),
                    // Group chats are never message-requests.
                    is_request: false,
                })
            })
            .collect::<Vec<_>>();

        groups.sort_by(|left, right| {
            right
                .is_pinned
                .cmp(&left.is_pinned)
                .then_with(|| {
                    right
                        .last_message_at_secs
                        .unwrap_or_default()
                        .cmp(&left.last_message_at_secs.unwrap_or_default())
                })
                .then_with(|| left.display_name.cmp(&right.display_name))
        });
        MutualGroupsSnapshot { groups }
    }

    pub(super) fn build_group_details_snapshot(
        &self,
        group_id: &str,
    ) -> Option<GroupDetailsSnapshot> {
        let logged_in = self.logged_in.as_ref()?;
        let group = self.groups.get(group_id)?;
        let local_owner_hex = logged_in.owner_pubkey.to_hex();
        let social_ctx = self.social_connection_context();
        let creator = group.created_by.to_string();
        let mut members = group
            .members
            .iter()
            .map(|owner| {
                let owner_hex = owner.to_string();
                let owner = PublicKey::parse(&owner_hex).ok();
                GroupMemberSnapshot {
                    social_connection: self.social_connection_with_context(&social_ctx, &owner_hex),
                    owner_pubkey_hex: owner_hex.clone(),
                    display_name: self.owner_display_label(&owner_hex),
                    npub: owner
                        .and_then(owner_npub_from_owner)
                        .unwrap_or_else(|| owner_hex.to_string()),
                    picture_url: self.owner_picture_url(&owner_hex),
                    is_admin: group
                        .admins
                        .iter()
                        .any(|admin| admin.to_string() == owner_hex),
                    is_creator: owner_hex == creator,
                    is_local_owner: owner_hex == local_owner_hex,
                }
            })
            .collect::<Vec<_>>();
        members.sort_by(|left, right| {
            right
                .is_local_owner
                .cmp(&left.is_local_owner)
                .then_with(|| right.is_creator.cmp(&left.is_creator))
                .then_with(|| right.is_admin.cmp(&left.is_admin))
                .then_with(|| left.owner_pubkey_hex.cmp(&right.owner_pubkey_hex))
        });

        let creator_npub = PublicKey::parse(&creator)
            .ok()
            .and_then(owner_npub_from_owner)
            .unwrap_or_else(|| creator.clone());
        let is_muted = self.is_chat_muted(&group_chat_id(&group.group_id));
        let picture_url = self.group_picture_url(group);
        let about = group.about.clone();

        let invite_links = self.group_invite_snapshots(group_id);
        Some(GroupDetailsSnapshot {
            group_id: group.group_id.clone(),
            name: group.name.clone(),
            picture_url,
            about,
            created_by_display_name: self.owner_display_label(&creator),
            created_by_npub: creator_npub,
            can_manage: group
                .admins
                .iter()
                .any(|admin| admin.to_string() == local_owner_hex),
            is_muted,
            revision: group.revision,
            members,
            invite_links,
        })
    }

    /// Read a group's picture URL. Prefers the picture carried in the new
    /// metadata snapshot (ndr >=0.0.144), but falls back to the legacy
    /// `group_pictures` map populated from the old GROUP_PICTURE_KIND control
    /// rumor / the legacy `picture` SQL column, so users who upgrade keep
    /// seeing pictures set under the old scheme until someone changes them.
    pub(super) fn group_picture_url(&self, group: &GroupSnapshot) -> Option<String> {
        let raw = group
            .picture
            .clone()
            .or_else(|| self.group_pictures.get(&group.group_id).cloned());
        normalize_profile_url(raw)
    }

    pub(super) fn can_use_chats(&self) -> bool {
        matches!(
            self.logged_in
                .as_ref()
                .map(|logged_in| logged_in.authorization_state),
            Some(LocalAuthorizationState::Authorized)
        )
    }

    pub(super) fn emit_account_bundle_update(&self, owner_keys: Option<&Keys>, device_keys: &Keys) {
        let device_nsec = device_keys
            .secret_key()
            .to_bech32()
            .unwrap_or_else(|_| device_keys.secret_key().to_secret_hex());
        let owner_nsec = owner_keys.map(|keys| {
            keys.secret_key()
                .to_bech32()
                .unwrap_or_else(|_| keys.secret_key().to_secret_hex())
        });
        let owner_pubkey_hex = owner_keys
            .map(|keys| keys.public_key().to_hex())
            .or_else(|| {
                self.logged_in
                    .as_ref()
                    .map(|logged_in| logged_in.owner_pubkey.to_hex())
            })
            .unwrap_or_default();
        let _ = self.update_tx.send(AppUpdate::PersistAccountBundle {
            rev: self.state.rev,
            owner_nsec,
            owner_pubkey_hex,
            device_nsec,
        });
    }

    pub(super) fn emit_state(&mut self) {
        if self.batch.depth > 0 {
            self.batch.dirty_state = true;
            return;
        }
        self.emit_state_inner();
    }

    fn emit_state_inner(&mut self) {
        self.refresh_user_profiles();
        // Skip the push if nothing user-visible changed since the last
        // emit. Compare every field except `rev`, which we own and bump
        // ourselves. On Android debug each FullState push triggers a
        // full Compose recomposition of ChatScreen (~400-1000 ms of UI
        // thread). The post-OpenChat cascade (SyncComplete →
        // FetchCatchUpEvents → ...) was producing 3-4 redundant pushes
        // and >1 s of Skipped frames each time.
        if self.has_emitted_state {
            let unchanged = {
                let last = self
                    .shared_state
                    .read()
                    .unwrap_or_else(|poison| poison.into_inner());
                state_content_eq(&last, &self.state, self.app_in_foreground)
            };
            if unchanged {
                return;
            }
        }

        self.state.rev = self.state.rev.saturating_add(1);
        let t0 = crate::perflog::now_ms();
        let snapshot = self.state.clone();
        let shared_snapshot = snapshot.clone();
        let t_clone1 = crate::perflog::now_ms();
        // The FFI state/search/chat reads share this lock. Deep-cloning the
        // new history and dropping the old one under its exclusive guard
        // blocks those reads for work that needs no lock at all.
        let previous = {
            let mut slot = self
                .shared_state
                .write()
                .unwrap_or_else(|poison| poison.into_inner());
            std::mem::replace(&mut *slot, shared_snapshot)
        };
        let t_shared = crate::perflog::now_ms();
        drop(previous);
        self.has_emitted_state = true;
        let _ = self.update_tx.send(AppUpdate::FullState(snapshot));
        crate::perflog!(
            "emit_state rev={} clone_ms={} shared_write_ms={} total_ms={} chats={} cur_chat_msgs={}",
            self.state.rev,
            t_clone1.saturating_sub(t0),
            t_shared.saturating_sub(t_clone1),
            crate::perflog::now_ms().saturating_sub(t0),
            self.state.chat_list.len(),
            self.state.current_chat.as_ref().map(|c| c.messages.len()).unwrap_or(0)
        );
    }

    /// Mark mobile push state as affected by the current mutation.
    /// Rebuilds recompute the lightweight author snapshot immediately,
    /// but callers still use this as the semantic marker for changes
    /// that can alter the push subscription body.
    pub(super) fn mark_mobile_push_dirty(&mut self) {
        self.mobile_push_dirty = true;
    }

    /// Enter a batch scope. While `batch.depth > 0`, calls to
    /// `rebuild_state` / `emit_state` / `persist_best_effort` are deferred
    /// and coalesced into a single rebuild + persist + emit at the
    /// outermost `exit_batch()`. The protocol engine's own `persist()`
    /// is also gated so an N-event catch-up issues one engine write
    /// instead of N — each engine write serializes the full session +
    /// group manager state and holds the SQLite connection mutex while
    /// it runs, so coalescing is what keeps UI reads responsive on iOS.
    pub(super) fn enter_batch(&mut self) {
        self.batch.depth = self.batch.depth.saturating_add(1);
        if let Some(engine) = self.protocol_engine.as_ref() {
            engine.enter_batch();
        }
    }

    pub(super) fn exit_batch(&mut self) {
        if self.batch.depth == 0 {
            return;
        }
        if self.batch.depth == 1 {
            // Receipt fanout mutates ratchets too. Keep it inside the protocol
            // batch so a group page writes one checkpoint, not one per author.
            let pending = std::mem::take(&mut self.pending_outgoing_receipts);
            for ((chat_id, receipt_type), mut ids) in pending {
                ids.sort();
                ids.dedup();
                if !ids.is_empty() {
                    self.send_receipt_inner(&chat_id, &receipt_type, ids);
                }
            }
            // Commit local messages/read state and expose the UI update before
            // serializing the potentially large protocol backlog. Delivery
            // acknowledgements produced by the app commit join this checkpoint.
            if std::mem::take(&mut self.batch.dirty_persist) {
                self.persist_best_effort_inner();
            }
            if std::mem::take(&mut self.batch.dirty_state) {
                self.rebuild_state_inner();
                self.emit_state_inner();
            }
        }
        self.batch.depth -= 1;
        if let Some(engine) = self.protocol_engine.as_mut() {
            let result = {
                let _phase = crate::perflog::phase("protocol.exit_batch");
                engine.exit_batch()
            };
            if let Err(error) = result {
                self.push_debug_log("protocol.persist.batch_flush_failed", error.to_string());
            }
        }
        if self.batch.depth > 0 {
            return;
        }
        self.flush_mesh_protocol_subscriptions();
        self.flush_device_sync_snapshot();
    }
}

pub(crate) fn relay_connection_status(status: RelayStatus) -> &'static str {
    match status {
        RelayStatus::Connected => "connected",
        RelayStatus::Initialized | RelayStatus::Pending | RelayStatus::Connecting => "connecting",
        RelayStatus::Sleeping => "sleeping",
        RelayStatus::Disconnected | RelayStatus::Terminated => "offline",
        RelayStatus::Banned => "blocked",
    }
}

#[cfg(test)]
#[path = "tests/projection.rs"]
mod tests;
