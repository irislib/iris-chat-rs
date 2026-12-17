use super::*;

impl AppCore {
    pub(super) fn logout(&mut self) {
        self.logout_inner(true);
    }

    pub(super) fn reset_in_memory_session_preserving_persistence(&mut self) {
        self.logout_inner(false);
    }

    fn logout_inner(&mut self, clear_persistence: bool) {
        self.deferred_startup_restore = None;
        self.pending_session_startup_follow_up = false;
        self.private_contacts.reset();
        self.stop_remote_signer();
        self.stop_device_link_signer();
        self.pending_signer_login = None;
        self.leave_group_call();
        self.finish_call("Call ended");
        self.calls = calls::CallRuntime::default();
        self.push_debug_log("session.logout", "clearing runtime state");
        let previous_rev = self.state.rev;
        self.stop_pending_linked_device();
        self.stop_device_sync_for_logout();
        self.clear_attachment_service();
        self.clear_update_sources();
        self.reset_pending_invite_acceptance();
        self.private_chat_invites.clear();
        self.issued_invites.clear();
        self.pending_invite_upload = None;
        self.pending_private_invite_responses.clear();
        self.pending_private_invite_cleanup_retry = false;
        self.new_chat_notifications.clear();
        self.timers.device_invite_poll = self.timers.device_invite_poll.saturating_add(1);
        self.timers.chat_mute_expiry = self.timers.chat_mute_expiry.wrapping_add(1);
        self.timers.message_expiry = self.timers.message_expiry.wrapping_add(1);
        self.timers.protocol_reconnect = self.timers.protocol_reconnect.saturating_add(1);
        self.timers.protocol_liveness = self.timers.protocol_liveness.saturating_add(1);
        self.protocol_engine = None;
        if let Some(logged_in) = self.logged_in.take() {
            self.runtime.spawn(async move {
                logged_in.client.unsubscribe_all().await;
                let _ = logged_in.client.shutdown().await;
                drop(logged_in);
            });
        }

        self.clear_chats_and_deletions();
        self.active_chat_id = None;
        self.screen_stack.clear();
        self.owner_profiles.clear();
        self.profile_metadata_fetch_inflight.clear();
        self.app_keys.clear();
        self.reset_direct_chat_capability_runtime();
        self.reset_user_discovery_runtime();
        self.groups.clear();
        self.group_member_add_notice_ids.clear();
        self.group_pictures.clear();
        self.chat_message_ttl_seconds.clear();
        self.recent_handshake_peers.clear();
        self.seen_event_ids.clear();
        self.seen_event_order.clear();
        self.typing_floor_secs.clear();
        self.debug_log.clear();
        self.debug_event_counters = DebugEventCounters::default();
        self.protocol_subscription_runtime = ProtocolSubscriptionRuntime::default();
        self.reset_public_discovery();
        self.relay_transport_runtime = RelayTransportRuntime::default();
        self.relay_status.watch_generation = self.relay_status.watch_generation.wrapping_add(1);
        self.relay_status.watch_urls.clear();
        self.relay_status.by_url.clear();
        self.relay_connected_count = 0;
        self.all_relays_offline_since_secs = None;
        self.debug_snapshot.write_generation = self.debug_snapshot.write_generation.wrapping_add(1);
        self.debug_snapshot.write_inflight = false;
        self.debug_snapshot.write_dirty = false;
        self.cached_mobile_push = MobilePushSyncSnapshot::default();
        self.mobile_push_dirty = true;
        self.clear_request_decisions_cache();
        self.has_emitted_state = false;
        self.next_message_id = 1;
        self.state = AppState::empty();
        self.state.rev = previous_rev;
        if clear_persistence {
            self.clear_persistence_best_effort();
        }
        self.emit_state();
    }
}
