use super::*;

pub(super) const BLOCK_CONTROL_KIND: u32 = 10454;
const MAX_REVISION: u64 = 9_007_199_254_740_991;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct BlockState {
    v: u8,
    owner: String,
    pub(super) target: String,
    blocked: bool,
    revision: u64,
    blocked_since: Option<u64>,
    // Legacy wire field. Blocks no longer create chat deletions.
    deleted_at: u64,
}

pub(super) fn block_event_state(event: &PrivateEvent) -> Option<BlockState> {
    if event.kind.as_u16() != BLOCK_CONTROL_KIND as u16
        || event.content.len() > 2048
        || event.tags.len() != 2
        || event.verify().is_err()
    {
        return None;
    }
    let state: BlockState = serde_json::from_str(&event.content).ok()?;
    if state.v != 1
        || state.revision > MAX_REVISION
        || PublicKey::from_hex(&state.owner).ok()?.to_hex() != state.owner
        || PublicKey::from_hex(&state.target).ok()?.to_hex() != state.target
        || state.owner == state.target
        || (state.blocked && state.blocked_since.is_none())
        || state
            .blocked_since
            .is_some_and(|time| time == 0 || time > event.created_at.as_secs())
        || state.deleted_at > event.created_at.as_secs().saturating_add(300)
        || !event
            .tags
            .iter()
            .any(|tag| tag.as_slice() == ["p", &state.owner])
        || !event
            .tags
            .iter()
            .any(|tag| tag.as_slice() == ["d", &format!("iris:block:{}", state.target)])
    {
        return None;
    }
    Some(state)
}

pub(super) fn block_event_version(event: &PrivateEvent) -> Option<(u64, bool, String, String)> {
    let state = block_event_state(event)?;
    // A concurrent block wins an unblock at the same revision. A subsequent
    // explicit unblock increments the observed revision and always wins.
    Some((
        state.revision,
        state.blocked,
        event.pubkey.to_hex(),
        event.id.to_hex(),
    ))
}

// Every transition remains an unsigned State record. Unlike a last-value head,
// this log can repair multiple offline block/unblock intervals without widening
// them across the allowed gaps. The in-memory projection keeps reads cheap.
#[derive(Default)]
pub(super) struct PrivateBlockPolicy {
    events: BTreeMap<String, PrivateEvent>,
    intervals: Vec<(u64, Option<u64>)>,
}
impl PrivateBlockPolicy {
    fn head(&self) -> Option<&PrivateEvent> {
        self.events
            .values()
            .max_by_key(|event| block_event_version(event))
    }
    fn rebuild(&mut self) {
        let mut events = self
            .events
            .values()
            .filter_map(|event| {
                Some((
                    block_event_version(event)?,
                    event,
                    block_event_state(event)?,
                ))
            })
            .collect::<Vec<_>>();
        events.sort_by(|a, b| a.0.cmp(&b.0));
        self.intervals.clear();
        for (index, (_, event, state)) in events.iter().enumerate() {
            if state.blocked {
                let since = state.blocked_since.unwrap_or(event.created_at.as_secs());
                let until = events
                    .iter()
                    .skip(index + 1)
                    .find(|(_, _, next)| !next.blocked)
                    .map(|(_, event, _)| event.created_at.as_secs().max(since.saturating_add(1)));
                self.intervals.push((since, until));
            } else if let Some(since) = state.blocked_since {
                // The unblock explicitly attests its observed interval, so live
                // delivery remains safe when it arrives before the older block.
                // Timestamps have second precision: a block and unblock in
                // the same second must still suppress that indistinguishable second.
                let until = event.created_at.as_secs().max(since.saturating_add(1));
                self.intervals.push((since, Some(until)));
            }
        }
        self.normalize_intervals();
    }
    fn normalize_intervals(&mut self) {
        self.intervals
            .sort_by_key(|(since, until)| (*since, until.unwrap_or(u64::MAX)));
        let mut merged: Vec<(u64, Option<u64>)> = Vec::new();
        for (since, until) in self.intervals.drain(..) {
            if let Some(previous) = merged
                .last_mut()
                .filter(|previous| previous.1.is_none_or(|end| since <= end))
            {
                previous.1 = match (previous.1, until) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    _ => None,
                };
            } else {
                merged.push((since, until));
            }
        }
        self.intervals = merged;
    }
    fn suppresses(&self, created: u64) -> bool {
        self.intervals
            .iter()
            .any(|(since, until)| created >= *since && until.is_none_or(|until| created < until))
    }
}

impl AppCore {
    pub(super) fn block_visibility_revision(&self) -> u64 {
        self.private_block_revision
    }

    pub(super) fn block_intervals_with_event(
        &self,
        event: &PrivateEvent,
    ) -> anyhow::Result<String> {
        let owner = self
            .logged_in
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("No account"))?
            .owner_pubkey
            .to_hex();
        let mut events = self
            .private_blocks
            .values()
            .flat_map(|policy| policy.events.values().cloned())
            .collect::<Vec<_>>();
        events.push(event.clone());
        blocked_intervals_json(events, &owner)
    }

    pub(super) fn private_block_event_allowed(&self, event: &PrivateEvent) -> bool {
        block_event_state(event).is_some_and(|state| {
            self.logged_in
                .as_ref()
                .is_some_and(|login| state.owner == login.owner_pubkey.to_hex())
        }) && event.created_at.as_secs() <= unix_now().get().saturating_add(300)
    }

    pub(super) fn private_block_event(&self, target: &str) -> Option<PrivateEvent> {
        self.private_blocks
            .get(target)
            .and_then(|policy| policy.head())
            .cloned()
    }

    pub(super) fn block_allows_history(&self, _chat: &str, author: &str, created: u64) -> bool {
        self.private_blocks
            .get(author)
            .is_none_or(|policy| !policy.suppresses(created))
    }

    pub(super) fn project_private_block(&mut self, event: &PrivateEvent) -> bool {
        let Some(incoming) = block_event_state(event) else {
            return false;
        };
        let previous_visibility = self.capture_block_visibility_snapshot(&incoming.target);
        let policy = self
            .private_blocks
            .entry(incoming.target.clone())
            .or_default();
        let policy_changed = policy
            .events
            .insert(event.id.to_hex(), event.clone())
            .is_none();
        policy.rebuild();
        if policy_changed {
            self.private_block_revision = self.private_block_revision.wrapping_add(1);
        }
        let Some(state) = policy.head().and_then(block_event_state) else {
            return false;
        };
        let Ok(target_key) = PublicKey::from_hex(&state.target) else {
            return false;
        };
        let deleted_at = policy
            .events
            .values()
            .filter_map(block_event_state)
            .map(|state| state.deleted_at)
            .max()
            .unwrap_or(0);
        // Cancel pending sends through each block's start, extending through
        // completed blocked intervals. Hold newer work while blocked: an old
        // transition can precede its unblock during startup or catch-up.
        // A legacy deletion timestamp can retire sends, but never delete history.
        let retirement_cutoff = policy
            .intervals
            .iter()
            .map(|(since, until)| until.map_or(*since, |until| until.saturating_sub(1)))
            .max()
            .unwrap_or(0)
            .max(deleted_at);
        let changed = self.is_owner_blocked(&state.target) != state.blocked;
        if state.blocked && !self.is_owner_blocked(&state.target) {
            // Fail closed while cancelling, including a storage failure below.
            self.preferences
                .blocked_owner_pubkeys
                .push(state.target.clone());
        }
        if let Some(engine) = self.protocol_engine.as_mut() {
            engine.hold_pending_direct_sends(target_key, true);
        }
        if retirement_cutoff > 0
            && !self.cancel_direct_sends_for_block(&state.target, Some(retirement_cutoff))
        {
            if !self.is_owner_blocked(&state.target) {
                self.preferences
                    .blocked_owner_pubkeys
                    .push(state.target.clone());
            }
            return false;
        }
        if let Some(engine) = self.protocol_engine.as_mut() {
            engine.hold_pending_direct_sends(target_key, state.blocked);
        }
        self.preferences
            .blocked_owner_pubkeys
            .retain(|key| key != &state.target);
        if state.blocked {
            self.preferences
                .blocked_owner_pubkeys
                .push(state.target.clone());
            self.preferences.blocked_owner_pubkeys.sort();
            self.typing_indicators
                .retain(|_, indicator| indicator.author_owner_hex != state.target);
            self.new_chat_notifications.remove(&state.target);
            if let Some(thread) = self.threads.get_mut(&state.target) {
                thread.unread_count = 0;
            }
            self.cancel_direct_files_for_chat(&state.target);
            self.remove_blocked_owner_from_group_calls(&state.target);
            if self.calls.active.is_some()
                && self
                    .state
                    .call
                    .as_ref()
                    .is_some_and(|call| call.chat_id == state.target)
            {
                self.finish_call("Call ended");
            }
        }
        if policy_changed || changed {
            self.reconcile_threads_after_block_change(&state.target, previous_visibility);
        }
        if changed {
            self.bump_user_discovery_revision();
            self.request_protocol_subscription_refresh();
            self.mark_mobile_push_dirty();
        }
        if policy_changed && !changed {
            self.bump_user_discovery_revision();
        }
        true
    }

    pub(super) fn set_user_blocked(&mut self, target: &str, blocked: bool) {
        let Ok(target) = PublicKey::parse(target.trim()) else {
            return;
        };
        let target = target.to_hex();
        if self.is_owner_blocked(&target) == blocked {
            return;
        }
        if let Err(error) = self.write_private_block(&target, blocked, false) {
            self.push_debug_log("block.save_failed", error.to_string());
            self.state.toast = Some("Could not save blocked user. Try again.".into());
        }
        self.rebuild_persist_and_emit_state();
    }

    fn write_private_block(
        &mut self,
        target: &str,
        blocked: bool,
        legacy: bool,
    ) -> anyhow::Result<()> {
        let login = self
            .logged_in
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("No account"))?;
        let owner = login.owner_pubkey;
        anyhow::ensure!(target != owner.to_hex(), "Cannot block yourself");
        let previous = self
            .private_block_event(target)
            .and_then(|event| block_event_state(&event));
        let revision = if legacy {
            0
        } else {
            previous.as_ref().map_or(1, |state| state.revision + 1)
        };
        anyhow::ensure!(revision <= MAX_REVISION, "Block revision exhausted");
        let mut now = unix_now().get().max(
            self.private_block_event(target)
                .map_or(0, |event| event.created_at.as_secs()),
        );
        if blocked && !legacy {
            let has_same_second_incoming = self.threads.get(target).is_some_and(|thread| {
                thread.messages.iter().any(|message| {
                    !message.is_outgoing
                        && matches!(message.kind, ChatMessageKind::User)
                        && message.created_at_secs == now
                })
            });
            if has_same_second_incoming {
                now = now.saturating_add(1);
            }
        }
        let state = BlockState {
            v: 1,
            owner: owner.to_hex(),
            target: target.into(),
            blocked,
            revision,
            blocked_since: if blocked {
                Some(now)
            } else {
                previous.as_ref().and_then(|state| state.blocked_since)
            },
            // Keep the v1 field for older readers without issuing a deletion.
            deleted_at: 0,
        };
        let event = PrivateEvent::from_unsigned(
            EventBuilder::new(
                Kind::Custom(BLOCK_CONTROL_KIND as u16),
                serde_json::to_string(&state)?,
            )
            .tag(nostr::Tag::public_key(owner))
            .tag(nostr::Tag::identifier(format!("iris:block:{target}")))
            .allow_self_tagging()
            .custom_created_at(Timestamp::from_secs(now))
            .build(login.device_keys.public_key()),
        );
        anyhow::ensure!(
            self.apply_private_block_event(event.clone()),
            "Block not persisted"
        );
        // The current authorized sibling's encrypted envelope explicitly attests
        // this private account state. The original signed writer may since have
        // been removed; its signature protects integrity, not current access.
        let content =
            serde_json::json!({"type":"private-block-state","v":1,"event":event}).to_string();
        let unsigned = EventBuilder::new(Kind::Custom(BLOCK_CONTROL_KIND as u16), content)
            .tag(nostr::Tag::public_key(owner))
            .allow_self_tagging()
            .build(owner);
        self.send_protocol_engine_unsigned_event_to_local_siblings(
            owner,
            &owner.to_hex(),
            unsigned,
            "block.self_sync",
        );
        self.broadcast_device_sync_snapshot();
        Ok(())
    }

    pub(super) fn migrate_legacy_blocks(&mut self) {
        for target in self.preferences.blocked_owner_pubkeys.clone() {
            if self.private_block_event(&target).is_none() {
                if let Err(error) = self.write_private_block(&target, true, true) {
                    self.push_debug_log("block.migrate_failed", error.to_string());
                }
            }
        }
    }

    pub(super) fn current_blocked_intervals_json(&self) -> Option<String> {
        if self.private_blocks.is_empty() {
            return None;
        }
        let mut intervals = Vec::new();
        for (author, policy) in &self.private_blocks {
            for (since, until) in &policy.intervals {
                intervals.push(serde_json::json!({
                    "author": author,
                    "since": since,
                    "until": until,
                }));
            }
        }
        serde_json::to_string(&intervals).ok()
    }

    pub(super) fn current_hidden_group_authors_json(&self) -> Option<String> {
        (self.preferences.hide_blocked_group_messages
            && !self.preferences.blocked_owner_pubkeys.is_empty())
        .then(|| serde_json::to_string(&self.preferences.blocked_owner_pubkeys).ok())
        .flatten()
    }

    fn capture_block_visibility_snapshot(
        &self,
        target: &str,
    ) -> BTreeMap<String, (u64, Option<Vec<String>>)> {
        let affected_chats: Vec<String> = self
            .threads
            .keys()
            .filter(|chat_id| chat_id.as_str() == target || is_group_chat_id(chat_id))
            .cloned()
            .collect();
        self.capture_visibility_unread_tails(&affected_chats)
    }

    fn capture_visibility_unread_tails(
        &self,
        chat_ids: &[String],
    ) -> BTreeMap<String, (u64, Option<Vec<String>>)> {
        let mut snapshot = BTreeMap::new();
        for chat_id in chat_ids {
            let Some(thread) = self.threads.get(chat_id) else {
                continue;
            };
            if thread.unread_count == 0 {
                snapshot.insert(chat_id.clone(), (0, Some(Vec::new())));
                continue;
            }
            let unread_window = usize::try_from(thread.unread_count).unwrap_or(usize::MAX);
            let visible_unread_ids: Vec<String> = thread
                .messages
                .iter()
                .rev()
                .filter(|message| {
                    !message.is_outgoing
                        && message.delivery != DeliveryState::Seen
                        && !message.deleted_for_everyone
                        && !self.message_is_hidden(chat_id, message)
                })
                .take(unread_window)
                .map(|message| message.id.clone())
                .collect();
            let full_tail = visible_unread_ids.len() as u64 >= thread.unread_count;
            snapshot.insert(
                chat_id.clone(),
                (thread.unread_count, full_tail.then_some(visible_unread_ids)),
            );
        }
        snapshot
    }

    pub(super) fn reconcile_group_threads_after_hide_toggle(&mut self, enabled: bool) {
        let group_chats: Vec<String> = self
            .threads
            .keys()
            .filter(|chat_id| is_group_chat_id(chat_id))
            .cloned()
            .collect();
        let previous = self.capture_visibility_unread_tails(&group_chats);
        self.preferences.hide_blocked_group_messages = enabled;
        self.reconcile_threads_after_visibility_change(group_chats, previous);
    }

    fn reconcile_threads_after_block_change(
        &mut self,
        target: &str,
        previous: BTreeMap<String, (u64, Option<Vec<String>>)>,
    ) {
        let affected_chats: Vec<String> = self
            .threads
            .keys()
            .filter(|chat_id| chat_id.as_str() == target || is_group_chat_id(chat_id))
            .cloned()
            .collect();
        self.reconcile_threads_after_visibility_change(affected_chats, previous);
    }

    fn reconcile_threads_after_visibility_change(
        &mut self,
        affected_chats: Vec<String>,
        previous: BTreeMap<String, (u64, Option<Vec<String>>)>,
    ) {
        if affected_chats.is_empty() {
            return;
        }
        let hidden_group_authors_json = self.current_hidden_group_authors_json();
        let intervals_json = self.current_blocked_intervals_json();
        for chat_id in affected_chats {
            let hidden_for_chat = is_group_chat_id(&chat_id)
                .then_some(hidden_group_authors_json.as_deref())
                .flatten();
            let (visible_updated_at, final_unread) = {
                let Some(thread) = self.threads.get(&chat_id) else {
                    continue;
                };
                let (prev_unread, prev_visible_tail) = previous
                    .get(&chat_id)
                    .cloned()
                    .unwrap_or((thread.unread_count, None));
                let final_unread = if !is_group_chat_id(&chat_id)
                    && self.is_owner_blocked(&chat_id)
                {
                    0
                } else if prev_unread == 0 {
                    0
                } else if let Some(tail_ids) = prev_visible_tail {
                    let tail_set: HashSet<&str> = tail_ids.iter().map(String::as_str).collect();
                    thread
                        .messages
                        .iter()
                        .filter(|message| {
                            tail_set.contains(message.id.as_str())
                                && !self.message_is_hidden(&chat_id, message)
                        })
                        .count() as u64
                } else {
                    self.app_store
                        .visible_unread_count_in_tail(
                            &chat_id,
                            prev_unread,
                            hidden_for_chat,
                            intervals_json.as_deref(),
                        )
                        .unwrap_or_else(|_| self.thread_visible_unread_count(thread))
                        .min(prev_unread)
                };
                (self.thread_visible_updated_at_secs(thread), final_unread)
            };
            self.hydrate_thread_from_storage_with_visibility(
                &chat_id,
                hidden_for_chat,
                intervals_json.as_deref(),
                false,
            );
            let final_updated_at = self
                .threads
                .get(&chat_id)
                .map(|thread| self.thread_visible_updated_at_secs(thread))
                .unwrap_or(visible_updated_at);
            if let Some(thread) = self.threads.get_mut(&chat_id) {
                thread.updated_at_secs = final_updated_at;
                thread.unread_count = final_unread;
            }
            if let Err(error) = self.app_store.update_thread_unread_and_updated(
                &chat_id,
                final_unread,
                final_updated_at,
            ) {
                self.push_debug_log("block.reconcile.storage_error", error.to_string());
            }
        }
    }

    pub(super) fn receive_block_control(
        &mut self,
        owner: PublicKey,
        device: Option<PublicKey>,
        content: &str,
    ) -> bool {
        if content.len() > 8192
            || self
                .logged_in
                .as_ref()
                .is_none_or(|login| login.owner_pubkey != owner)
            || !device.is_some_and(|device| self.device_sync_peer_is_authorized(&device.to_hex()))
        {
            return true;
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Control {
            #[serde(rename = "type")]
            kind: String,
            v: u8,
            event: PrivateEvent,
        }
        let Ok(control) = serde_json::from_str::<Control>(content) else {
            return true;
        };
        if control.kind != "private-block-state"
            || control.v != 1
            || !self.private_block_event_allowed(&control.event)
        {
            return true;
        }
        if !self.apply_private_block_event(control.event) {
            return false;
        }
        self.rebuild_persist_and_emit_state();
        self.broadcast_device_sync_snapshot();
        true
    }
}

// Shared by actor projection and the read-only pagination/search connection.
// Invalid stored signed state is an error, never silently treated as no blocks.
pub(super) fn blocked_intervals_json(
    events: Vec<PrivateEvent>,
    owner: &str,
) -> anyhow::Result<String> {
    let mut policies: BTreeMap<String, PrivateBlockPolicy> = BTreeMap::new();
    for event in events {
        let state = block_event_state(&event)
            .ok_or_else(|| anyhow::anyhow!("Invalid private block state"))?;
        anyhow::ensure!(state.owner == owner, "Private block account mismatch");
        policies
            .entry(state.target)
            .or_default()
            .events
            .insert(event.id.to_hex(), event);
    }
    let mut intervals = Vec::new();
    for (author, mut policy) in policies {
        policy.rebuild();
        for (since, until) in policy.intervals {
            intervals.push(serde_json::json!({"author":author,"since":since,"until":until}));
        }
    }
    Ok(serde_json::to_string(&intervals)?)
}
